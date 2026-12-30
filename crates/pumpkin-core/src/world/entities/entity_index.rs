use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use pumpkin_data::entity::EntityType;
use pumpkin_util::math::boundingbox::BoundingBox;
use rustc_hash::{FxHashMap, FxHashSet};
use uuid::Uuid;

use crate::entity::EntityBase;
use crate::entity::mob::has_game_event_listener;
use crate::entity::player::Player;
use crossbeam::atomic::AtomicCell;

type Registry = Vec<Arc<dyn EntityBase>>;
type PlayerRegistry = Vec<Arc<Player>>;
type Cell = [i32; 3];

// 8-block cells reduce contention and cluster sizes in dense mob pens while keeping
// 16-40 block spatial queries to compact cell ranges.
const ENTITY_CELL_SIZE: f64 = 8.0;
// Smaller cells keep clustered players spread across buckets during push queries.
const PLAYER_CELL_SIZE: f64 = 4.0;
// This limits index allocation, not entity size or query coverage.
const MAX_ENTITY_CELLS: u64 = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
struct CellRange {
    min: Cell,
    max: Cell,
}

impl CellRange {
    fn of(area: &BoundingBox, cell_size: f64) -> Option<Self> {
        let min = [area.min.x, area.min.y, area.min.z];
        let max = [area.max.x, area.max.y, area.max.z];
        if min
            .iter()
            .zip(max)
            .any(|(min, max)| !min.is_finite() || !max.is_finite() || *min > max)
        {
            return None;
        }
        Some(Self {
            min: min.map(|n| (n / cell_size).floor() as i32),
            max: max.map(|n| (n / cell_size).floor() as i32),
        })
    }

    fn count(self) -> u64 {
        self.min
            .into_iter()
            .zip(self.max)
            .fold(1u64, |count, (min, max)| {
                count.saturating_mul((i64::from(max) - i64::from(min) + 1) as u64)
            })
    }

    fn cells(self) -> impl Iterator<Item = Cell> {
        (self.min[0]..=self.max[0]).flat_map(move |x| {
            (self.min[1]..=self.max[1])
                .flat_map(move |y| (self.min[2]..=self.max[2]).map(move |z| [x, y, z]))
        })
    }

    fn contains(self, cell: Cell) -> bool {
        (0..3).all(|axis| self.min[axis] <= cell[axis] && cell[axis] <= self.max[axis])
    }
}

fn remove_unordered(bucket: &mut Vec<usize>, slot: usize) {
    if let Some(pos) = bucket.iter().position(|&member| member == slot) {
        bucket.swap_remove(pos);
    }
}

fn is_non_pushable_clutter(entity_type: &'static EntityType) -> bool {
    entity_type == &EntityType::ITEM
        || entity_type == &EntityType::EXPERIENCE_ORB
        || entity_type == &EntityType::ARROW
        || entity_type == &EntityType::SPECTRAL_ARROW
        || entity_type == &EntityType::TRIDENT
}

fn push_unique_slot(
    slots: &mut Vec<usize>,
    seen: &mut Option<FxHashSet<usize>>,
    slot: usize,
    need_dedup: bool,
    limit: usize,
) -> bool {
    if need_dedup {
        if slots.len() <= 32 {
            if slots.contains(&slot) {
                return false;
            }
        } else {
            let set = seen.get_or_insert_with(|| slots.iter().copied().collect());
            if !set.insert(slot) {
                return false;
            }
        }
    }
    slots.push(slot);
    slots.len() >= limit
}

fn update_cell_membership(
    cells: &mut FxHashMap<Cell, Vec<usize>>,
    oversized: &mut Vec<usize>,
    slot: usize,
    previous: Option<CellRange>,
    next: Option<CellRange>,
) {
    match (previous, next) {
        (Some(prev), Some(nxt)) => {
            for cell in prev.cells() {
                if !nxt.contains(cell)
                    && let Some(members) = cells.get_mut(&cell)
                {
                    remove_unordered(members, slot);
                    if members.is_empty() {
                        cells.remove(&cell);
                    }
                }
            }
            for cell in nxt.cells() {
                if !prev.contains(cell) {
                    cells.entry(cell).or_default().push(slot);
                }
            }
        }
        (Some(prev), None) => {
            for cell in prev.cells() {
                if let Some(members) = cells.get_mut(&cell) {
                    remove_unordered(members, slot);
                    if members.is_empty() {
                        cells.remove(&cell);
                    }
                }
            }
            oversized.push(slot);
        }
        (None, Some(nxt)) => {
            remove_unordered(oversized, slot);
            for cell in nxt.cells() {
                cells.entry(cell).or_default().push(slot);
            }
        }
        (None, None) => {}
    }
}

fn may_be_collidable(entity: &dyn EntityBase) -> bool {
    let entity_type = entity.get_entity().entity_type;
    entity.is_collidable(None)
        || entity_type == &EntityType::HAPPY_GHAST
        || entity_type == &EntityType::SHULKER
}

struct Index {
    registry: Weak<Registry>,
    epoch: u64,
    indexed_len: usize,
    entries: Vec<Option<Arc<dyn EntityBase>>>,
    live_count: usize,
    has_duplicate_uuids: bool,
    ptrs: Vec<usize>,
    slots: FxHashMap<i32, usize>,
    uuids: FxHashMap<Uuid, usize>,
    ranges: Vec<Option<CellRange>>,
    /// Copy of each entity's bounds, so exact tests skip the entity itself.
    bounds: Vec<AtomicCell<BoundingBox>>,
    types: Vec<&'static EntityType>,
    /// Mobs with game event listeners, in list order.
    listeners: Vec<usize>,
    /// Potentially solid/collidable entities (boats, rafts, shulkers, happy ghasts, cushions).
    collidables: Vec<usize>,
    // Parts can extend beyond the parent box. Keep them out of ticking and saving.
    parts: Vec<Weak<dyn EntityBase>>,
    cells: FxHashMap<Cell, Vec<usize>>,
    oversized: Vec<usize>,
}

impl Default for Index {
    fn default() -> Self {
        Self {
            registry: Weak::new(),
            epoch: u64::MAX,
            indexed_len: 0,
            entries: Vec::new(),
            live_count: 0,
            has_duplicate_uuids: false,
            ptrs: Vec::new(),
            slots: FxHashMap::default(),
            uuids: FxHashMap::default(),
            ranges: Vec::new(),
            bounds: Vec::new(),
            types: Vec::new(),
            listeners: Vec::new(),
            collidables: Vec::new(),
            parts: Vec::new(),
            cells: FxHashMap::default(),
            oversized: Vec::new(),
        }
    }
}

impl Index {
    fn matches(&self, registry: &Arc<Registry>, current_epoch: u64) -> bool {
        self.epoch == current_epoch && self.registry.as_ptr() == Arc::as_ptr(registry)
    }

    fn prefix_matches(&self, registry: &Registry) -> bool {
        self.entries.len() == self.indexed_len
            && self.ptrs.len() == self.indexed_len
            && registry.len() >= self.indexed_len
            && self
                .ptrs
                .iter()
                .zip(registry.iter())
                .all(|(&ptr, registered)| ptr == Arc::as_ptr(registered).cast::<()>().addr())
    }

    fn index_slot(&mut self, registered: &Arc<dyn EntityBase>) {
        let slot = self.entries.len();
        let entity = registered.get_entity();
        self.entries.push(Some(Arc::clone(registered)));
        self.live_count += 1;
        self.ptrs.push(Arc::as_ptr(registered).cast::<()>().addr());
        self.slots.insert(entity.entity_id, slot);
        // The first in list order wins, like a linear search.
        match self.uuids.entry(entity.entity_uuid) {
            std::collections::hash_map::Entry::Occupied(_) => {
                self.has_duplicate_uuids = true;
            }
            std::collections::hash_map::Entry::Vacant(vacant) => {
                vacant.insert(slot);
            }
        }
        self.types.push(entity.entity_type);
        if let Some(mob) = registered.get_mob() {
            if has_game_event_listener(mob) {
                self.listeners.push(slot);
            }
            mob.collect_sub_entities(&mut self.parts);
        }
        if may_be_collidable(registered.as_ref()) {
            self.collidables.push(slot);
        }
        let bounds = entity.bounding_box.load();
        self.bounds.push(AtomicCell::new(bounds));
        let range = Self::entity_range(&bounds);
        self.ranges.push(range);
        self.insert(slot, range);
    }

    fn remove_by_id(&mut self, entity_id: i32) -> bool {
        let Some(slot) = self.slots.remove(&entity_id) else {
            return false;
        };
        if let Some(entry) = self.entries[slot].take() {
            self.live_count = self.live_count.saturating_sub(1);
            let uuid = entry.get_entity().entity_uuid;
            if self.uuids.get(&uuid) == Some(&slot) {
                self.uuids.remove(&uuid);
            }
            if !self.parts.is_empty()
                && let Some(mob) = entry.get_mob()
            {
                let mut removed_parts = Vec::new();
                mob.collect_sub_entities(&mut removed_parts);
                if !removed_parts.is_empty() {
                    self.parts
                        .retain(|part| !removed_parts.iter().any(|r| Weak::ptr_eq(part, r)));
                }
            }
        }
        self.ptrs[slot] = 0;
        if let Some(prev_range) = self.ranges[slot].take() {
            for cell in prev_range.cells() {
                if let Some(members) = self.cells.get_mut(&cell) {
                    remove_unordered(members, slot);
                    if members.is_empty() {
                        self.cells.remove(&cell);
                    }
                }
            }
        } else {
            remove_unordered(&mut self.oversized, slot);
        }
        if !self.listeners.is_empty()
            && let Some(pos) = self.listeners.iter().position(|&s| s == slot)
        {
            self.listeners.remove(pos);
        }
        if !self.collidables.is_empty() {
            remove_unordered(&mut self.collidables, slot);
        }
        true
    }

    fn needs_compaction(&self) -> bool {
        self.entries.len() > 4096 && self.live_count.saturating_mul(4) < self.entries.len()
    }

    fn sync(&mut self, registry: &Arc<Registry>, current_epoch: u64) {
        if self.epoch == current_epoch
            && self.indexed_len > 0
            && registry.len() >= self.indexed_len
            && self.prefix_matches(registry)
        {
            let extra = registry.len() - self.indexed_len;
            if extra > 0 {
                self.entries.reserve(extra);
                self.ptrs.reserve(extra);
                self.slots.reserve(extra);
                self.uuids.reserve(extra);
                self.ranges.reserve(extra);
                self.bounds.reserve(extra);
                self.types.reserve(extra);
                let base = self.indexed_len;
                for registered in &registry[base..] {
                    self.index_slot(registered);
                }
                self.indexed_len = registry.len();
            }
            self.registry = Arc::downgrade(registry);
        } else {
            self.rebuild(registry, current_epoch);
        }
    }

    fn rebuild(&mut self, registry: &Arc<Registry>, current_epoch: u64) {
        let len = registry.len();
        self.entries.clear();
        self.live_count = 0;
        self.has_duplicate_uuids = false;
        self.ptrs.clear();
        self.slots.clear();
        self.uuids.clear();
        self.ranges.clear();
        self.cells.clear();
        self.oversized.clear();
        self.types.clear();
        self.bounds.clear();
        self.listeners.clear();
        self.collidables.clear();
        self.parts.clear();
        self.entries.reserve(len);
        self.ptrs.reserve(len);
        self.slots.reserve(len);
        self.uuids.reserve(len);
        self.ranges.reserve(len);
        self.bounds.reserve(len);
        self.types.reserve(len);
        for registered in registry.iter() {
            self.index_slot(registered);
        }
        self.registry = Arc::downgrade(registry);
        self.epoch = current_epoch;
        self.indexed_len = len;
    }

    fn entity_range(area: &BoundingBox) -> Option<CellRange> {
        CellRange::of(area, ENTITY_CELL_SIZE).filter(|range| range.count() <= MAX_ENTITY_CELLS)
    }

    fn insert(&mut self, slot: usize, range: Option<CellRange>) {
        if let Some(range) = range {
            for cell in range.cells() {
                self.cells.entry(cell).or_default().push(slot);
            }
        } else {
            self.oversized.push(slot);
        }
    }

    fn update(&mut self, entity_id: i32, area: &BoundingBox) {
        let Some(&slot) = self.slots.get(&entity_id) else {
            return;
        };
        self.bounds[slot].store(*area);
        let next = Self::entity_range(area);
        let previous = self.ranges[slot];
        if previous == next {
            return;
        }
        update_cell_membership(&mut self.cells, &mut self.oversized, slot, previous, next);
        self.ranges[slot] = next;
    }

    fn intersects(&self, slot: usize, area: &BoundingBox) -> bool {
        area.intersects(&self.bounds[slot].load())
    }

    fn collect_intersecting_slots(
        &self,
        area: &BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
        slots: &mut Vec<usize>,
    ) {
        self.collect_candidates(area, matches, slots);
        slots.retain(|&slot| self.intersects(slot, area));
    }

    /// Collects up to `limit` distinct non-clutter slots whose bounds intersect `area`,
    /// stopping immediately once `limit` is reached without sorting.
    fn collect_intersecting_push_slots(
        &self,
        area: &BoundingBox,
        limit: usize,
        slots: &mut Vec<usize>,
    ) {
        slots.clear();
        if limit == 0 {
            return;
        }
        let Some(range) = CellRange::of(area, ENTITY_CELL_SIZE) else {
            for slot in 0..self.entries.len() {
                if self.entries[slot].is_some()
                    && !is_non_pushable_clutter(self.types[slot])
                    && self.intersects(slot, area)
                {
                    slots.push(slot);
                    if slots.len() >= limit {
                        return;
                    }
                }
            }
            return;
        };
        let mut has_oversized = false;
        for &slot in &self.oversized {
            if !is_non_pushable_clutter(self.types[slot]) && self.intersects(slot, area) {
                has_oversized = true;
                slots.push(slot);
                if slots.len() >= limit {
                    return;
                }
            }
        }
        let mut cell_hits = 0usize;
        let mut seen: Option<FxHashSet<usize>> = None;
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    cell_hits += 1;
                    let need_dedup = cell_hits > 1 || has_oversized;
                    for &slot in members {
                        if !is_non_pushable_clutter(self.types[slot])
                            && self.intersects(slot, area)
                            && push_unique_slot(slots, &mut seen, slot, need_dedup, limit)
                        {
                            return;
                        }
                    }
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    cell_hits += 1;
                    let need_dedup = cell_hits > 1 || has_oversized;
                    for &slot in members {
                        if !is_non_pushable_clutter(self.types[slot])
                            && self.intersects(slot, area)
                            && push_unique_slot(slots, &mut seen, slot, need_dedup, limit)
                        {
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Collects slots in registry order whose type passes `matches` and whose cells touch `area`.
    fn collect_candidates(
        &self,
        area: &BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
        slots: &mut Vec<usize>,
    ) {
        slots.clear();
        let matches = |slot: &usize| matches(self.types[*slot]);
        let Some(range) = CellRange::of(area, ENTITY_CELL_SIZE) else {
            slots.extend(
                (0..self.entries.len()).filter(|slot| self.entries[*slot].is_some() && matches(slot)),
            );
            return;
        };
        let has_oversized = if self.oversized.is_empty() {
            false
        } else {
            slots.extend(self.oversized.iter().copied().filter(matches));
            !slots.is_empty()
        };
        let mut cell_hits = 0usize;
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    cell_hits += 1;
                    slots.extend(members.iter().copied().filter(matches));
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    cell_hits += 1;
                    slots.extend(members.iter().copied().filter(matches));
                }
            }
        }
        // Buckets are unordered for O(1) push/swap_remove, so always sort to preserve
        // registry order and dedup when entities may span multiple buckets.
        if slots.len() > 1 {
            slots.sort_unstable();
            if cell_hits > 1 || (has_oversized && cell_hits > 0) {
                slots.dedup();
            }
        }
    }

    fn any_intersecting(
        &self,
        area: &BoundingBox,
        predicate: &impl Fn(&dyn EntityBase) -> bool,
    ) -> bool {
        let matches_slot = |slot: usize| {
            self.intersects(slot, area)
                && self
                    .entries
                    .get(slot)
                    .and_then(Option::as_ref)
                    .is_some_and(|entity| predicate(entity.as_ref()))
        };
        if let Some(range) = CellRange::of(area, ENTITY_CELL_SIZE) {
            if self.oversized.iter().copied().any(matches_slot) {
                return true;
            }
            if range.count() <= self.cells.len() as u64 {
                for cell in range.cells() {
                    if let Some(members) = self.cells.get(&cell)
                        && members.iter().copied().any(matches_slot)
                    {
                        return true;
                    }
                }
            } else {
                for (&cell, members) in &self.cells {
                    if range.contains(cell) && members.iter().copied().any(matches_slot) {
                        return true;
                    }
                }
            }
        } else if (0..self.entries.len()).any(matches_slot) {
            return true;
        }
        self.parts.iter().filter_map(Weak::upgrade).any(|part| {
            let entity = part.get_entity();
            entity.bounding_box.load().intersects(area) && predicate(part.as_ref())
        })
    }

    fn has_other_intersecting(&self, area: &BoundingBox, self_id: i32) -> bool {
        let matches_slot = |slot: usize| {
            self.intersects(slot, area)
                && self
                    .entries
                    .get(slot)
                    .and_then(Option::as_ref)
                    .is_some_and(|entity| entity.get_entity().entity_id != self_id)
        };
        if let Some(range) = CellRange::of(area, ENTITY_CELL_SIZE) {
            if self.oversized.iter().copied().any(matches_slot) {
                return true;
            }
            if range.count() <= self.cells.len() as u64 {
                for cell in range.cells() {
                    if let Some(members) = self.cells.get(&cell)
                        && members.iter().copied().any(matches_slot)
                    {
                        return true;
                    }
                }
            } else {
                for (&cell, members) in &self.cells {
                    if range.contains(cell) && members.iter().copied().any(matches_slot) {
                        return true;
                    }
                }
            }
        } else if (0..self.entries.len()).any(matches_slot) {
            return true;
        }
        self.parts.iter().filter_map(Weak::upgrade).any(|part| {
            let entity = part.get_entity();
            entity.entity_id != self_id && entity.bounding_box.load().intersects(area)
        })
    }
}

#[derive(Default)]
struct PlayerIndex {
    registry: Weak<PlayerRegistry>,
    slots: FxHashMap<i32, usize>,
    uuids: FxHashMap<Uuid, usize>,
    ranges: Vec<Option<CellRange>>,
    bounds: Vec<AtomicCell<BoundingBox>>,
    cells: FxHashMap<Cell, Vec<usize>>,
    oversized: Vec<usize>,
}

impl PlayerIndex {
    fn matches(&self, registry: &Arc<PlayerRegistry>) -> bool {
        self.registry.as_ptr() == Arc::as_ptr(registry)
    }

    fn rebuild(&mut self, registry: &Arc<PlayerRegistry>) {
        let len = registry.len();
        self.slots.clear();
        self.uuids.clear();
        self.ranges.clear();
        self.cells.clear();
        self.oversized.clear();
        self.bounds.clear();
        self.slots.reserve(len);
        self.uuids.reserve(len);
        self.ranges.reserve(len);
        self.bounds.reserve(len);
        for (slot, player) in registry.iter().enumerate() {
            let entity = player.get_entity();
            self.slots.insert(entity.entity_id, slot);
            self.uuids.entry(player.gameprofile.id).or_insert(slot);
            let bounds = entity.bounding_box.load();
            self.bounds.push(AtomicCell::new(bounds));
            let range = Self::player_range(&bounds);
            self.ranges.push(range);
            self.insert(slot, range);
        }
        self.registry = Arc::downgrade(registry);
    }

    fn player_range(area: &BoundingBox) -> Option<CellRange> {
        CellRange::of(area, PLAYER_CELL_SIZE).filter(|range| range.count() <= MAX_ENTITY_CELLS)
    }

    fn insert(&mut self, slot: usize, range: Option<CellRange>) {
        if let Some(range) = range {
            for cell in range.cells() {
                self.cells.entry(cell).or_default().push(slot);
            }
        } else {
            self.oversized.push(slot);
        }
    }

    fn update(&mut self, entity_id: i32, area: &BoundingBox) {
        let Some(&slot) = self.slots.get(&entity_id) else {
            return;
        };
        self.bounds[slot].store(*area);
        let next = Self::player_range(area);
        let previous = self.ranges[slot];
        if previous == next {
            return;
        }
        update_cell_membership(&mut self.cells, &mut self.oversized, slot, previous, next);
        self.ranges[slot] = next;
    }

    fn intersects(&self, slot: usize, area: &BoundingBox) -> bool {
        area.intersects(&self.bounds[slot].load())
    }

    fn collect_intersecting_slots(&self, area: &BoundingBox, slots: &mut Vec<usize>) {
        self.collect_candidates(area, slots);
        slots.retain(|&slot| self.intersects(slot, area));
    }

    /// Collects up to `limit` distinct player slots whose bounds intersect `area`,
    /// stopping immediately once `limit` is reached without sorting.
    fn collect_intersecting_push_slots(
        &self,
        area: &BoundingBox,
        limit: usize,
        slots: &mut Vec<usize>,
    ) {
        slots.clear();
        if limit == 0 {
            return;
        }
        let Some(range) = CellRange::of(area, PLAYER_CELL_SIZE) else {
            for slot in 0..self.bounds.len() {
                if self.intersects(slot, area) {
                    slots.push(slot);
                    if slots.len() >= limit {
                        return;
                    }
                }
            }
            return;
        };
        let mut has_oversized = false;
        for &slot in &self.oversized {
            if self.intersects(slot, area) {
                has_oversized = true;
                slots.push(slot);
                if slots.len() >= limit {
                    return;
                }
            }
        }
        let mut cell_hits = 0usize;
        let mut seen: Option<FxHashSet<usize>> = None;
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    cell_hits += 1;
                    let need_dedup = cell_hits > 1 || has_oversized;
                    for &slot in members {
                        if self.intersects(slot, area)
                            && push_unique_slot(slots, &mut seen, slot, need_dedup, limit)
                        {
                            return;
                        }
                    }
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    cell_hits += 1;
                    let need_dedup = cell_hits > 1 || has_oversized;
                    for &slot in members {
                        if self.intersects(slot, area)
                            && push_unique_slot(slots, &mut seen, slot, need_dedup, limit)
                        {
                            return;
                        }
                    }
                }
            }
        }
    }

    fn collect_candidates(&self, area: &BoundingBox, slots: &mut Vec<usize>) {
        slots.clear();
        let Some(range) = CellRange::of(area, PLAYER_CELL_SIZE) else {
            slots.extend(0..self.bounds.len());
            return;
        };
        let has_oversized = if self.oversized.is_empty() {
            false
        } else {
            slots.extend_from_slice(&self.oversized);
            true
        };
        let mut cell_hits = 0usize;
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    cell_hits += 1;
                    slots.extend(members.iter().copied());
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    cell_hits += 1;
                    slots.extend(members.iter().copied());
                }
            }
        }
        // Buckets are unordered for O(1) push/swap_remove, so always sort to preserve
        // registry order and dedup when players may span multiple buckets.
        if slots.len() > 1 {
            slots.sort_unstable();
            if cell_hits > 1 || (has_oversized && cell_hits > 0) {
                slots.dedup();
            }
        }
    }

    fn any_intersecting(
        &self,
        registry: &Arc<PlayerRegistry>,
        area: &BoundingBox,
        predicate: &impl Fn(&dyn EntityBase) -> bool,
    ) -> bool {
        let matches_slot = |slot: usize| {
            self.intersects(slot, area)
                && registry
                    .get(slot)
                    .is_some_and(|player| predicate(player.as_ref()))
        };
        if let Some(range) = CellRange::of(area, PLAYER_CELL_SIZE) {
            if self.oversized.iter().copied().any(matches_slot) {
                return true;
            }
            if range.count() <= self.cells.len() as u64 {
                for cell in range.cells() {
                    if let Some(members) = self.cells.get(&cell)
                        && members.iter().copied().any(matches_slot)
                    {
                        return true;
                    }
                }
            } else {
                for (&cell, members) in &self.cells {
                    if range.contains(cell) && members.iter().copied().any(matches_slot) {
                        return true;
                    }
                }
            }
            false
        } else {
            (0..self.bounds.len()).any(matches_slot)
        }
    }

    fn has_other_intersecting(
        &self,
        registry: &Arc<PlayerRegistry>,
        area: &BoundingBox,
        self_id: i32,
    ) -> bool {
        let matches_slot = |slot: usize| {
            self.intersects(slot, area)
                && registry
                    .get(slot)
                    .is_some_and(|player| player.entity_id() != self_id)
        };
        if let Some(range) = CellRange::of(area, PLAYER_CELL_SIZE) {
            if self.oversized.iter().copied().any(matches_slot) {
                return true;
            }
            if range.count() <= self.cells.len() as u64 {
                for cell in range.cells() {
                    if let Some(members) = self.cells.get(&cell)
                        && members.iter().copied().any(matches_slot)
                    {
                        return true;
                    }
                }
            } else {
                for (&cell, members) in &self.cells {
                    if range.contains(cell) && members.iter().copied().any(matches_slot) {
                        return true;
                    }
                }
            }
            false
        } else {
            (0..self.bounds.len()).any(matches_slot)
        }
    }
}

/// Releases a reserved entity UUID when `World::add_entity_silent` finishes or unwinds.
pub struct PendingUuidGuard<'a> {
    pending_uuids: &'a Mutex<FxHashSet<Uuid>>,
    uuid: Uuid,
}

impl Drop for PendingUuidGuard<'_> {
    fn drop(&mut self) {
        self.pending_uuids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.uuid);
    }
}

std::thread_local! {
    static ENTITY_SLOTS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    static ENTITY_ARCS: std::cell::RefCell<Vec<Arc<dyn EntityBase>>> = const { std::cell::RefCell::new(Vec::new()) };
    static PLAYER_SLOTS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

struct EntityArcGuard {
    buf: Vec<Arc<dyn EntityBase>>,
}

impl EntityArcGuard {
    fn take() -> Self {
        let buf = ENTITY_ARCS.with(|cell| {
            cell.try_borrow_mut().map_or_else(
                |_| Vec::new(),
                |mut slot| {
                    let mut taken = std::mem::take(&mut *slot);
                    taken.clear();
                    taken
                },
            )
        });
        Self { buf }
    }
}

impl std::ops::Deref for EntityArcGuard {
    type Target = Vec<Arc<dyn EntityBase>>;

    fn deref(&self) -> &Self::Target {
        &self.buf
    }
}

impl std::ops::DerefMut for EntityArcGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.buf
    }
}

impl Drop for EntityArcGuard {
    fn drop(&mut self) {
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        ENTITY_ARCS.with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut()
                && buf.capacity() > slot.capacity()
            {
                *slot = buf;
            }
        });
    }
}

struct SlotGuard {
    key: &'static std::thread::LocalKey<std::cell::RefCell<Vec<usize>>>,
    buf: Vec<usize>,
}

impl SlotGuard {
    fn take(key: &'static std::thread::LocalKey<std::cell::RefCell<Vec<usize>>>) -> Self {
        let buf = key.with(|cell| {
            cell.try_borrow_mut().map_or_else(
                |_| Vec::new(),
                |mut slot| {
                    let mut taken = std::mem::take(&mut *slot);
                    taken.clear();
                    taken
                },
            )
        });
        Self { key, buf }
    }
}

impl std::ops::Deref for SlotGuard {
    type Target = Vec<usize>;

    fn deref(&self) -> &Self::Target {
        &self.buf
    }
}

impl std::ops::DerefMut for SlotGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.buf
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        self.key.with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut()
                && buf.capacity() > slot.capacity()
            {
                *slot = buf;
            }
        });
    }
}

/// Live broad phase for the world's non-player entity queries.
#[derive(Default)]
pub struct EntityIndex {
    inner: RwLock<Index>,
    players: RwLock<PlayerIndex>,
    pending_uuids: Mutex<FxHashSet<Uuid>>,
    epoch: AtomicU64,
}

impl EntityIndex {
    /// Marks the entity registry as having had removals or reorderings so the next
    /// index sync performs a full rebuild instead of an incremental append.
    pub fn bump_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// Incrementally indexes newly appended entities from `prev_registry` -> `new_registry`
    /// in O(added) without an O(N) `prefix_matches` scan when the index is already caught up.
    pub fn append_from_rcu(&self, prev_registry: &Arc<Registry>, new_registry: &Arc<Registry>) {
        let current_epoch = self.epoch.load(Ordering::Acquire);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current_epoch = self.epoch.load(Ordering::Acquire).max(current_epoch);
        if index.matches(prev_registry, current_epoch) && new_registry.len() >= prev_registry.len()
        {
            let base = prev_registry.len();
            let extra = new_registry.len() - base;
            if extra > 0 {
                index.entries.reserve(extra);
                index.ptrs.reserve(extra);
                index.slots.reserve(extra);
                index.uuids.reserve(extra);
                index.ranges.reserve(extra);
                index.bounds.reserve(extra);
                index.types.reserve(extra);
                for registered in &new_registry[base..] {
                    index.index_slot(registered);
                }
            }
            index.indexed_len = new_registry.len();
            index.registry = Arc::downgrade(new_registry);
        }
    }

    /// Incrementally removes `entity_id` after `prev_registry` -> `new_registry` in O(1),
    /// avoiding a full index rebuild. Returns `false` if the index was stale or had duplicate
    /// UUIDs, in which case the caller should call [`Self::bump_epoch`].
    #[must_use]
    pub fn remove_from_rcu(
        &self,
        prev_registry: &Arc<Registry>,
        new_registry: &Arc<Registry>,
        entity_id: i32,
    ) -> bool {
        let current_epoch = self.epoch.load(Ordering::Acquire);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current_epoch = self.epoch.load(Ordering::Acquire).max(current_epoch);
        if !index.matches(prev_registry, current_epoch) || index.has_duplicate_uuids {
            return false;
        }
        let removed = index.remove_by_id(entity_id);
        let expected_len = prev_registry.len().saturating_sub(usize::from(removed));
        if new_registry.len() != expected_len {
            return false;
        }
        index.registry = Arc::downgrade(new_registry);
        index.indexed_len = new_registry.len();
        if index.needs_compaction() {
            index.rebuild(new_registry, current_epoch);
        }
        true
    }

    /// Immediately removes `entity_id` from spatial cells during a world tick so subsequent
    /// queries (such as chain explosions) in the same tick skip already-removed entities.
    pub fn mark_removed_in_tick(&self, entity_id: i32) {
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !index.has_duplicate_uuids {
            index.remove_by_id(entity_id);
        }
    }

    /// Rebinds the index to `new_registry` after `flush_pending_entity_removals` without
    /// rebuilding when every removed entity was already excised via [`Self::mark_removed_in_tick`].
    #[must_use]
    pub fn rebind_after_flush(
        &self,
        prev_registry: &Arc<Registry>,
        new_registry: &Arc<Registry>,
    ) -> bool {
        let current_epoch = self.epoch.load(Ordering::Acquire);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current_epoch = self.epoch.load(Ordering::Acquire).max(current_epoch);
        if !index.matches(prev_registry, current_epoch)
            || index.has_duplicate_uuids
            || index.live_count != new_registry.len()
        {
            return false;
        }
        index.registry = Arc::downgrade(new_registry);
        index.indexed_len = new_registry.len();
        if index.needs_compaction() {
            index.rebuild(new_registry, current_epoch);
        }
        true
    }

    /// Collects bounding boxes of solid/collidable entities overlapping `area` for `caller`,
    /// returning immediately when the world contains no potentially collidable entities
    /// (boats, rafts, shulkers, happy ghasts, cushions).
    pub fn collect_entity_collisions(
        &self,
        registry: &Arc<Registry>,
        area: &BoundingBox,
        self_id: i32,
        caller: &dyn EntityBase,
        out: &mut Vec<BoundingBox>,
    ) {
        let candidates: Vec<Arc<dyn EntityBase>> = self.with_index(registry, |index| {
            if index.collidables.is_empty() {
                return Vec::new();
            }
            let mut matched = Vec::new();
            for &slot in &index.collidables {
                if index.intersects(slot, area)
                    && let Some(entity) = index.entries[slot].as_ref()
                {
                    let other = entity.get_entity();
                    if other.entity_id != self_id && !other.is_removed() {
                        matched.push(Arc::clone(entity));
                    }
                }
            }
            matched
        });
        if candidates.is_empty() {
            return;
        }
        let self_entity = caller.get_entity();
        for entity in candidates {
            let other = entity.get_entity();
            crate::world::entity_islands::check_reached(other.entity_id);
            if !entity.is_spectator()
                && entity.is_collidable(Some(caller))
                && !self_entity.is_passenger_of_same_vehicle(other)
            {
                out.push(other.bounding_box.load());
            }
        }
    }

    /// Atomically reserves `uuid` if neither another pending registration nor `is_taken` owns it.
    pub fn try_claim_entity_uuid(
        &self,
        uuid: Uuid,
        is_taken: impl FnOnce() -> bool,
    ) -> Option<PendingUuidGuard<'_>> {
        let mut pending = self
            .pending_uuids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.contains(&uuid) || is_taken() {
            return None;
        }
        pending.insert(uuid);
        drop(pending);
        Some(PendingUuidGuard {
            pending_uuids: &self.pending_uuids,
            uuid,
        })
    }
    /// Rebuilds the entity and player spatial indices once up front if either is stale.
    pub fn ensure_fresh(&self, entities: &Arc<Registry>, players: &Arc<PlayerRegistry>) {
        let current_epoch = self.epoch.load(Ordering::Acquire);
        let entities_fresh = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .matches(entities, current_epoch);
        if !entities_fresh {
            let mut index = self
                .inner
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current_epoch = self.epoch.load(Ordering::Acquire);
            if !index.matches(entities, current_epoch) {
                index.sync(entities, current_epoch);
            }
        }
        let players_fresh = self
            .players
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .matches(players);
        if !players_fresh {
            let mut index = self
                .players
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !index.matches(players) {
                index.rebuild(players);
            }
        }
    }

    /// Read-only zero-allocation broad-phase check returning `true` on the first intersecting
    /// player or entity (including multipart sub-entities) satisfying `predicate`.
    #[must_use]
    pub fn any_intersecting_box(
        &self,
        entities: &Arc<Registry>,
        players: &Arc<PlayerRegistry>,
        bb: &BoundingBox,
        predicate: impl Fn(&dyn EntityBase) -> bool,
    ) -> bool {
        if self.with_players(players, |index| {
            index.any_intersecting(players, bb, &predicate)
        }) {
            return true;
        }
        self.with_index(entities, |index| index.any_intersecting(bb, &predicate))
    }

    /// Read-only zero-allocation broad-phase check returning `true` on the first intersecting
    /// entity, multipart sub-entity, or player whose `entity_id != self_id`.
    #[must_use]
    pub fn has_push_candidate(
        &self,
        entities: &Arc<Registry>,
        players: &Arc<PlayerRegistry>,
        bb: BoundingBox,
        self_id: i32,
    ) -> bool {
        if self.with_index(entities, |index| index.has_other_intersecting(&bb, self_id)) {
            return true;
        }
        self.with_players(players, |index| {
            index.has_other_intersecting(players, &bb, self_id)
        })
    }

    fn with_index<T>(&self, registry: &Arc<Registry>, query: impl FnOnce(&Index) -> T) -> T {
        let current_epoch = self.epoch.load(Ordering::Acquire);
        let index = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if index.matches(registry, current_epoch) {
            return query(&index);
        }
        drop(index);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current_epoch = self.epoch.load(Ordering::Acquire);
        if !index.matches(registry, current_epoch) {
            index.sync(registry, current_epoch);
        }
        query(&index)
    }

    fn with_players<T>(
        &self,
        registry: &Arc<PlayerRegistry>,
        query: impl FnOnce(&PlayerIndex) -> T,
    ) -> T {
        let index = self
            .players
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if index.matches(registry) {
            return query(&index);
        }
        drop(index);
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !index.matches(registry) {
            index.rebuild(registry);
        }
        query(&index)
    }

    #[expect(clippy::needless_pass_by_value)]
    pub fn query(
        &self,
        registry: Arc<Registry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        let mut slots = SlotGuard::take(&ENTITY_SLOTS);
        let (matched, parts) = self.with_index(&registry, |index| {
            index.collect_intersecting_slots(&area, |_| true, &mut slots);
            let mut matched = Vec::with_capacity(slots.len());
            for &slot in slots.iter() {
                if let Some(entity) = index.entries[slot].as_ref() {
                    matched.push(Arc::clone(entity));
                }
            }
            let parts: Vec<_> = if index.parts.is_empty() {
                Vec::new()
            } else {
                index
                    .parts
                    .iter()
                    .filter_map(Weak::upgrade)
                    .filter(|part| part.get_entity().bounding_box.load().intersects(&area))
                    .collect()
            };
            (matched, parts)
        });
        drop(slots);
        matched.into_iter().chain(parts)
    }

    pub(in crate::world) fn part_by_id(
        &self,
        registry: &Arc<Registry>,
        id: i32,
    ) -> Option<Arc<dyn EntityBase>> {
        self.with_index(registry, |index| {
            index
                .parts
                .iter()
                .filter_map(Weak::upgrade)
                .find(|part| part.get_entity().entity_id == id)
        })
    }

    /// Like [`Self::query`], limited to entity types that pass `matches`.
    #[expect(clippy::needless_pass_by_value)]
    pub fn query_types<F: Fn(&'static EntityType) -> bool>(
        &self,
        registry: Arc<Registry>,
        area: BoundingBox,
        matches: F,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<F> {
        let mut slots = SlotGuard::take(&ENTITY_SLOTS);
        let matched = self.with_index(&registry, |index| {
            index.collect_intersecting_slots(&area, matches, &mut slots);
            let mut matched = Vec::with_capacity(slots.len());
            for &slot in slots.iter() {
                if let Some(entity) = index.entries[slot].as_ref() {
                    matched.push(Arc::clone(entity));
                }
            }
            matched
        });
        drop(slots);
        matched.into_iter()
    }

    fn intersecting_entities(
        &self,
        registry: &Arc<Registry>,
        area: &BoundingBox,
        entities_out: &mut Vec<Arc<dyn EntityBase>>,
    ) -> Vec<Arc<dyn EntityBase>> {
        let mut slots = SlotGuard::take(&ENTITY_SLOTS);
        self.with_index(registry, |index| {
            index.collect_intersecting_slots(area, |_| true, &mut slots);
            entities_out.clear();
            entities_out.reserve(slots.len());
            for &slot in slots.iter() {
                if let Some(entity) = index.entries[slot].as_ref() {
                    entities_out.push(Arc::clone(entity));
                }
            }
            if index.parts.is_empty() {
                Vec::new()
            } else {
                index
                    .parts
                    .iter()
                    .filter_map(Weak::upgrade)
                    .filter(|part| part.get_entity().bounding_box.load().intersects(area))
                    .collect()
            }
        })
    }

    fn intersecting_players(
        &self,
        registry: &Arc<PlayerRegistry>,
        area: &BoundingBox,
        slots_out: &mut Vec<usize>,
    ) {
        self.with_players(registry, |index| {
            index.collect_intersecting_slots(area, slots_out);
        });
    }

    /// Collects non-player entities (and multipart sub-entities) whose bounds intersect `area`
    /// and whose position is within `radius_sq` of `center`, in registry order, filtering before
    /// cloning `Arc`s so entities outside the explosion sphere incur zero refcount traffic.
    pub fn collect_entities_in_sphere(
        &self,
        registry: &Arc<Registry>,
        area: &BoundingBox,
        center: &pumpkin_util::math::vector3::Vector3<f64>,
        radius_sq: f64,
        exclude_entity_id: Option<i32>,
        out: &mut Vec<(Arc<dyn EntityBase>, f64)>,
    ) {
        let mut slots = SlotGuard::take(&ENTITY_SLOTS);
        self.with_index(registry, |index| {
            index.collect_intersecting_slots(area, |_| true, &mut slots);
            for &slot in slots.iter() {
                if let Some(entity) = index.entries[slot].as_ref() {
                    let base = entity.get_entity();
                    if base.is_removed() || exclude_entity_id == Some(base.entity_id) {
                        continue;
                    }
                    let dist_sq = base.pos.load().squared_distance_to_vec(center);
                    if dist_sq <= radius_sq {
                        out.push((Arc::clone(entity), dist_sq));
                    }
                }
            }
            if !index.parts.is_empty() {
                for part in index.parts.iter().filter_map(Weak::upgrade) {
                    let base = part.get_entity();
                    if base.is_removed()
                        || exclude_entity_id == Some(base.entity_id)
                        || !base.bounding_box.load().intersects(area)
                    {
                        continue;
                    }
                    let dist_sq = base.pos.load().squared_distance_to_vec(center);
                    if dist_sq <= radius_sq {
                        out.push((part, dist_sq));
                    }
                }
            }
        });
    }

    /// Visits non-player entities (and multipart sub-entities) whose bounds intersect `area`, in
    /// registry order, using a thread-local buffer to avoid heap allocation.
    pub fn visit_entities_in_box(
        &self,
        registry: &Arc<Registry>,
        area: &BoundingBox,
        mut f: impl FnMut(&Arc<dyn EntityBase>),
    ) {
        let mut matched = EntityArcGuard::take();
        let parts = self.intersecting_entities(registry, area, &mut matched);
        for entity in matched.iter() {
            f(entity);
        }
        drop(matched);
        for part in &parts {
            f(part);
        }
    }

    /// Visits players whose bounds intersect `area`, in registry order, without cloning their
    /// `Arc`s.
    pub fn visit_players_in_box(
        &self,
        registry: &Arc<PlayerRegistry>,
        area: &BoundingBox,
        mut f: impl FnMut(&Arc<Player>),
    ) {
        let mut slots = SlotGuard::take(&PLAYER_SLOTS);
        self.intersecting_players(registry, area, &mut slots);
        for &slot in slots.iter() {
            if let Some(player) = registry.get(slot) {
                f(player);
            }
        }
    }

    /// Runs `f` with the intersecting non-player entities, multipart sub-entities, and player
    /// slots after releasing all index locks.
    pub(crate) fn with_intersecting_all<R>(
        &self,
        entities: &Arc<Registry>,
        players: &Arc<PlayerRegistry>,
        area: &BoundingBox,
        f: impl FnOnce(&mut Vec<Arc<dyn EntityBase>>, Vec<Arc<dyn EntityBase>>, &mut Vec<usize>) -> R,
    ) -> R {
        let mut matched = EntityArcGuard::take();
        let mut player_slots = SlotGuard::take(&PLAYER_SLOTS);
        let parts = self.intersecting_entities(entities, area, &mut matched);
        self.intersecting_players(players, area, &mut player_slots);
        f(&mut matched, parts, &mut player_slots)
    }

    /// Runs `f` with up to `limit` intersecting non-clutter non-player entities, multipart
    /// sub-entities, and player slots after releasing all index locks.
    ///
    /// When `limit == usize::MAX`, falls back to [`Self::with_intersecting_all`].
    pub(crate) fn with_intersecting_push_capped<R>(
        &self,
        entities: &Arc<Registry>,
        players: &Arc<PlayerRegistry>,
        area: &BoundingBox,
        limit: usize,
        f: impl FnOnce(&mut Vec<Arc<dyn EntityBase>>, Vec<Arc<dyn EntityBase>>, &mut Vec<usize>) -> R,
    ) -> R {
        if limit == usize::MAX {
            return self.with_intersecting_all(entities, players, area, f);
        }
        let mut entity_slots = SlotGuard::take(&ENTITY_SLOTS);
        let mut matched = EntityArcGuard::take();
        let mut player_slots = SlotGuard::take(&PLAYER_SLOTS);
        let parts = self.with_index(entities, |index| {
            index.collect_intersecting_push_slots(area, limit, &mut entity_slots);
            matched.clear();
            matched.reserve(entity_slots.len());
            for &slot in entity_slots.iter() {
                if let Some(entity) = index.entries[slot].as_ref() {
                    matched.push(Arc::clone(entity));
                }
            }
            if index.parts.is_empty() || matched.len() >= limit {
                Vec::new()
            } else {
                let remaining = limit - matched.len();
                index
                    .parts
                    .iter()
                    .filter_map(Weak::upgrade)
                    .filter(|part| part.get_entity().bounding_box.load().intersects(area))
                    .take(remaining)
                    .collect()
            }
        });
        drop(entity_slots);
        let remaining = limit.saturating_sub(matched.len().saturating_add(parts.len()));
        if remaining > 0 {
            self.with_players(players, |index| {
                index.collect_intersecting_push_slots(area, remaining, &mut player_slots);
            });
        }
        f(&mut matched, parts, &mut player_slots)
    }

    pub fn query_players(
        &self,
        registry: Arc<PlayerRegistry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<Player>> + use<> {
        let slots = self.with_players(&registry, |index| {
            let mut slots = Vec::new();
            index.collect_intersecting_slots(&area, &mut slots);
            slots
        });
        slots.into_iter().map(move |slot| registry[slot].clone())
    }

    /// Mobs with game event listeners whose body overlaps `area`, in list order.
    #[must_use]
    pub fn has_listeners(&self, registry: &Arc<Registry>) -> bool {
        self.with_index(registry, |index| !index.listeners.is_empty())
    }

    #[expect(clippy::needless_pass_by_value)]
    pub fn listeners(
        &self,
        registry: Arc<Registry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        let matched: Vec<Arc<dyn EntityBase>> = self.with_index(&registry, |index| {
            index
                .listeners
                .iter()
                .copied()
                .filter(|&slot| index.intersects(slot, &area))
                .filter_map(|slot| index.entries[slot].clone())
                .collect()
        });
        matched.into_iter()
    }

    /// Returns whether `uuid` is registered in either the entity or player registry in O(1).
    #[must_use]
    pub fn contains_uuid(
        &self,
        entities: &Arc<Registry>,
        players: &Arc<PlayerRegistry>,
        uuid: Uuid,
    ) -> bool {
        self.with_index(entities, |index| {
            index.uuids.get(&uuid).is_some_and(|&slot| {
                index
                    .entries
                    .get(slot)
                    .and_then(Option::as_ref)
                    .is_some_and(|e| !e.get_entity().is_removed())
            })
        }) || self.with_players(players, |index| index.uuids.contains_key(&uuid))
    }

    pub fn by_id(&self, registry: &Arc<Registry>, id: i32) -> Option<Arc<dyn EntityBase>> {
        self.with_index(registry, |index| {
            let slot = index.slots.get(&id).copied()?;
            index.entries[slot].clone()
        })
    }

    /// The first entity with `uuid` in registry order, without a scan.
    pub fn by_uuid(&self, registry: &Arc<Registry>, uuid: Uuid) -> Option<Arc<dyn EntityBase>> {
        self.with_index(registry, |index| {
            let slot = index.uuids.get(&uuid).copied()?;
            index.entries[slot].clone()
        })
    }

    pub fn player_by_id(&self, registry: &Arc<PlayerRegistry>, id: i32) -> Option<Arc<Player>> {
        let slot = self.with_players(registry, |index| index.slots.get(&id).copied())?;
        Some(registry[slot].clone())
    }

    pub fn player_by_uuid(
        &self,
        registry: &Arc<PlayerRegistry>,
        uuid: Uuid,
    ) -> Option<Arc<Player>> {
        let slot = self.with_players(registry, |index| index.uuids.get(&uuid).copied())?;
        Some(registry[slot].clone())
    }

    pub fn set_bounds(&self, entity_id: i32, bounds: &AtomicCell<BoundingBox>, area: BoundingBox) {
        let index = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = Index::entity_range(&area);
        match index.slots.get(&entity_id) {
            None => {
                bounds.store(area);
                return;
            }
            Some(&slot) if index.ranges[slot] == next => {
                index.bounds[slot].store(area);
                bounds.store(area);
                return;
            }
            Some(_) => {}
        }
        drop(index);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index.update(entity_id, &area);
        bounds.store(area);
    }

    pub fn set_player_bounds(
        &self,
        entity_id: i32,
        bounds: &AtomicCell<BoundingBox>,
        area: BoundingBox,
    ) {
        let index = self
            .players
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = PlayerIndex::player_range(&area);
        match index.slots.get(&entity_id) {
            None => {
                bounds.store(area);
                return;
            }
            Some(&slot) if index.ranges[slot] == next => {
                index.bounds[slot].store(area);
                bounds.store(area);
                return;
            }
            Some(_) => {}
        }
        drop(index);
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index.update(entity_id, &area);
        bounds.store(area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{
        Entity, ai::test_support::world, interaction::InteractionEntity, passive::cow::CowEntity,
    };
    use pumpkin_data::entity::EntityType;
    use pumpkin_util::math::vector3::Vector3;

    fn ids(world: &crate::world::World, area: &BoundingBox) -> Vec<i32> {
        world
            .get_entities_at_box(area)
            .iter()
            .map(|entity| entity.get_entity().entity_id)
            .collect()
    }

    #[test]
    fn cell_size_8_keeps_queries_compact_and_marks_huge_bounds_oversized() {
        // A 40-block box around the origin spans at most 6x6x6 = 216 cells at ENTITY_CELL_SIZE = 8.0.
        let query = BoundingBox::new(
            Vector3::new(-20.0, 44.0, -20.0),
            Vector3::new(20.0, 84.0, 20.0),
        );
        let range = CellRange::of(&query, ENTITY_CELL_SIZE);
        assert!(range.is_some_and(|r| r.count() <= 216));

        // A 220x1x220 interaction box spans 784 cells and must route to `oversized`.
        let wide = BoundingBox::new(
            Vector3::new(-10.0, 64.0, -110.0),
            Vector3::new(210.0, 65.0, 110.0),
        );
        assert!(CellRange::of(&wide, ENTITY_CELL_SIZE).is_some_and(|r| r.count() > MAX_ENTITY_CELLS));
        assert!(Index::entity_range(&wide).is_none());
    }

    #[test]
    fn player_cell_size_4_splits_clustered_players() {
        let a = BoundingBox::new(Vector3::new(0.2, 64.0, 0.2), Vector3::new(0.8, 65.8, 0.8));
        let b = BoundingBox::new(Vector3::new(4.2, 64.0, 0.2), Vector3::new(4.8, 65.8, 0.8));
        // Players 4 blocks apart share one 8x8x8 entity cell, but land in distinct 4x4x4 player cells.
        assert!(Index::entity_range(&a) == Index::entity_range(&b));
        let player_a = PlayerIndex::player_range(&a);
        let player_b = PlayerIndex::player_range(&b);
        assert!(player_a.is_some_and(|r| r.count() == 1));
        assert!(player_b.is_some_and(|r| r.count() == 1));
        assert!(player_a != player_b);
    }

    #[tokio::test]
    async fn queries_follow_moves_resizes_and_registry_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let body = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-4.7, 64.0, 0.0),
            &EntityType::COW,
        ));
        world.entities.store(Arc::new(vec![body.clone()]));
        let area = BoundingBox::new(
            Vector3::new(-4.2, 64.0, -0.1),
            Vector3::new(-4.1, 65.0, 0.1),
        );
        assert!(ids(&world, &area).is_empty());
        assert!(
            world
                .get_entity_by_uuid(body.get_entity().entity_uuid)
                .is_some()
        );
        let players = world.players.load();
        assert!(world.entity_index.contains_uuid(
            &world.entities.load(),
            &players,
            body.get_entity().entity_uuid,
        ));
        assert!(!world.entity_index.contains_uuid(
            &world.entities.load(),
            &players,
            Uuid::new_v4(),
        ));
        // A bound change within the same grid cells still changes exact membership.
        body.get_entity().set_pos(Vector3::new(-4.6, 64.0, 0.0));
        assert_eq!(ids(&world, &area), [body.get_entity().entity_id]);
        body.get_entity().set_pos(Vector3::new(8.0, 64.0, 0.0));
        assert!(ids(&world, &area).is_empty());
        body.get_entity().bounding_box.store(BoundingBox::new(
            Vector3::new(-5.0, 64.0, -13.0),
            Vector3::new(21.0, 65.0, 13.0),
        ));
        assert_eq!(ids(&world, &area), [body.get_entity().entity_id]);
        body.get_entity()
            .set_pose(pumpkin_data::entity::EntityPose::Dying);
        assert!(ids(&world, &area).is_empty());
        let replacement = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-4.0, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        world.entities.store(Arc::new(vec![replacement.clone()]));
        assert_eq!(ids(&world, &area), [replacement.entity.entity_id]);
        assert!(
            world
                .get_entity_by_id(body.get_entity().entity_id)
                .is_none()
        );
        assert!(
            world
                .get_entity_by_uuid(body.get_entity().entity_uuid)
                .is_none()
        );
        assert!(
            world
                .get_entity_by_uuid(replacement.entity.entity_uuid)
                .is_some()
        );
        assert!(!world.entity_index.contains_uuid(
            &world.entities.load(),
            &players,
            body.get_entity().entity_uuid,
        ));
        assert!(world.entity_index.contains_uuid(
            &world.entities.load(),
            &players,
            replacement.entity.entity_uuid,
        ));
        world.entities.store(Arc::new(Vec::new()));
        let removed = Arc::downgrade(&replacement);
        assert!(ids(&world, &area).is_empty());
        drop(replacement);
        assert!(removed.upgrade().is_none());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn queries_keep_order_and_coverage_across_cells_and_oversized_bounds()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let near = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-0.1, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        let wide = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(100.0, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        wide.set_width(220.0);
        world
            .entities
            .store(Arc::new(vec![wide.clone(), near.clone()]));
        let area = BoundingBox::new(Vector3::new(-1.0, 63.0, -1.0), Vector3::new(1.0, 66.0, 1.0));
        assert_eq!(
            ids(&world, &area),
            [wide.entity.entity_id, near.entity.entity_id]
        );
        let huge = BoundingBox::new(
            Vector3::new(-1e20, -1e20, -1e20),
            Vector3::new(1e20, 1e20, 1e20),
        );
        assert_eq!(
            ids(&world, &huge),
            [wide.entity.entity_id, near.entity.entity_id]
        );
        // Registry order can change independently of bounds, including island spawn ordering.
        world
            .entities
            .store(Arc::new(vec![near.clone(), wide.clone()]));
        assert_eq!(
            ids(&world, &area),
            [near.entity.entity_id, wide.entity.entity_id]
        );
        wide.set_width(1.0);
        assert_eq!(ids(&world, &area), [near.entity.entity_id]);
        let mut found = Vec::new();
        world.extend_entities_in_box_where(&mut found, usize::MAX, area, |_| true);
        assert_eq!(
            found
                .iter()
                .map(|entity| entity.get_entity().entity_id)
                .collect::<Vec<_>>(),
            [near.entity.entity_id]
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn transferred_bounds_update_the_destination_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let source_folder = tempfile::tempdir()?;
        let destination_folder = tempfile::tempdir()?;
        let source = world(&source_folder);
        let destination = world(&destination_folder);
        let body = CowEntity::new(Entity::new(
            source.clone(),
            Vector3::new(1.0, 64.0, 0.0),
            &EntityType::COW,
        ));
        let area = BoundingBox::new(Vector3::new(0.0, 63.0, -1.0), Vector3::new(2.0, 66.0, 1.0));
        source.entities.store(Arc::new(vec![body.clone()]));
        assert_eq!(ids(&source, &area), [body.get_entity().entity_id]);
        source.entities.store(Arc::new(Vec::new()));
        body.get_entity().set_world(destination.clone());
        destination.entities.store(Arc::new(vec![body.clone()]));
        assert_eq!(ids(&destination, &area), [body.get_entity().entity_id]);
        body.get_entity().set_pos(Vector3::new(20.0, 64.0, 0.0));
        assert!(ids(&source, &area).is_empty());
        assert!(ids(&destination, &area).is_empty());
        assert_eq!(
            ids(&destination, &area.expand(20.0, 0.0, 0.0)),
            [body.get_entity().entity_id]
        );
        source.level.shutdown().await;
        destination.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn incremental_append_updates_index_without_losing_prior_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let first = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::COW,
        ));
        let second = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(1.0, 64.0, 0.0),
            &EntityType::COW,
        ));
        let area = BoundingBox::new(Vector3::new(-2.0, 63.0, -2.0), Vector3::new(3.0, 66.0, 2.0));
        let players = world.players.load();

        world.entities.store(Arc::new(vec![first.clone()]));
        assert_eq!(ids(&world, &area), [first.get_entity().entity_id]);

        // Append without bumping the epoch to exercise the incremental path.
        world
            .entities
            .store(Arc::new(vec![first.clone(), second.clone()]));
        assert_eq!(
            ids(&world, &area),
            [first.get_entity().entity_id, second.get_entity().entity_id]
        );
        assert!(
            world
                .get_entity_by_id(first.get_entity().entity_id)
                .is_some()
        );
        assert!(
            world
                .get_entity_by_id(second.get_entity().entity_id)
                .is_some()
        );
        assert!(
            world
                .get_entity_by_uuid(first.get_entity().entity_uuid)
                .is_some()
        );
        assert!(
            world
                .get_entity_by_uuid(second.get_entity().entity_uuid)
                .is_some()
        );
        assert!(world.entity_index.contains_uuid(
            &world.entities.load(),
            &players,
            first.get_entity().entity_uuid,
        ));
        assert!(world.entity_index.contains_uuid(
            &world.entities.load(),
            &players,
            second.get_entity().entity_uuid,
        ));
        let (epoch, indexed_len, first_slot, second_slot) = {
            let guard = world
                .entity_index
                .inner
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                guard.epoch,
                guard.indexed_len,
                guard.slots.get(&first.get_entity().entity_id).copied(),
                guard.slots.get(&second.get_entity().entity_id).copied(),
            )
        };
        assert_eq!(epoch, 0);
        assert_eq!(indexed_len, 2);
        assert_eq!(first_slot, Some(0));
        assert_eq!(second_slot, Some(1));

        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn bump_epoch_forces_full_rebuild_after_removal()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let first = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::COW,
        ));
        let second = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(1.0, 64.0, 0.0),
            &EntityType::COW,
        ));
        let third = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(2.0, 64.0, 0.0),
            &EntityType::COW,
        ));
        let area = BoundingBox::new(Vector3::new(-2.0, 63.0, -2.0), Vector3::new(4.0, 66.0, 2.0));
        let players = world.players.load();

        world
            .entities
            .store(Arc::new(vec![first.clone(), second.clone()]));
        assert_eq!(
            ids(&world, &area),
            [first.get_entity().entity_id, second.get_entity().entity_id]
        );

        // Remove `first` and append `third` (same length), then bump epoch.
        world
            .entities
            .store(Arc::new(vec![second.clone(), third.clone()]));
        world.entity_index.bump_epoch();

        assert_eq!(
            ids(&world, &area),
            [second.get_entity().entity_id, third.get_entity().entity_id]
        );
        assert!(
            world
                .get_entity_by_id(first.get_entity().entity_id)
                .is_none()
        );
        assert!(
            world
                .get_entity_by_uuid(first.get_entity().entity_uuid)
                .is_none()
        );
        assert!(!world.entity_index.contains_uuid(
            &world.entities.load(),
            &players,
            first.get_entity().entity_uuid,
        ));
        assert!(world.entity_index.contains_uuid(
            &world.entities.load(),
            &players,
            third.get_entity().entity_uuid,
        ));
        let (epoch, indexed_len) = {
            let guard = world
                .entity_index
                .inner
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.epoch, guard.indexed_len)
        };
        assert_eq!(epoch, 1);
        assert_eq!(indexed_len, 2);

        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn contains_uuid_ignores_removed_entities() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let body = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::COW,
        ));
        let players = world.players.load();
        world.entities.store(Arc::new(vec![body.clone()]));
        let uuid = body.get_entity().entity_uuid;
        assert!(world.entity_index.contains_uuid(
            &world.entities.load(),
            &players,
            uuid,
        ));

        body.get_entity()
            .removal_reason
            .store(Some(crate::entity::RemovalReason::Discarded));
        body.get_entity().removed.store(true, Ordering::Release);
        assert!(!world.entity_index.contains_uuid(
            &world.entities.load(),
            &players,
            uuid,
        ));

        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn push_capped_limits_and_deduplicates_overlapping_entities()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        // Place non-pushable clutter first so the capped query proves it is skipped.
        let mut list: Vec<Arc<dyn EntityBase>> = Vec::with_capacity(80);
        for _ in 0..20 {
            let item_entity =
                Entity::new(world.clone(), Vector3::new(8.0, 64.0, 0.0), &EntityType::ITEM);
            list.push(Arc::new(item_entity));
        }
        // Place entities straddling a cell boundary (x = 8.0) so they occupy multiple cells.
        for i in 0..60 {
            let cow = CowEntity::new(Entity::new(
                world.clone(),
                Vector3::new(8.0 + (f64::from(i) * 0.001), 64.0, 0.0),
                &EntityType::COW,
            ));
            list.push(cow);
        }
        let entities = Arc::new(list);
        world.entities.store(entities.clone());
        let players = world.players.load();
        let area = BoundingBox::new(Vector3::new(7.0, 63.0, -1.0), Vector3::new(9.0, 66.0, 1.0));

        let limit = 40;
        let (found_len, unique_len, has_clutter) = world
            .entity_index
            .with_intersecting_push_capped(&entities, &players, &area, limit, |matched, parts, ps| {
                let seen: FxHashSet<i32> = matched
                    .iter()
                    .map(|e| e.get_entity().entity_id)
                    .collect();
                let clutter = matched
                    .iter()
                    .any(|e| e.get_entity().entity_type == &EntityType::ITEM);
                assert!(parts.is_empty());
                assert!(ps.is_empty());
                (matched.len(), seen.len(), clutter)
            });
        assert_eq!(found_len, limit);
        assert_eq!(unique_len, limit);
        assert!(!has_clutter);

        world.level.shutdown().await;
        Ok(())
    }
}
