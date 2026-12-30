use crate::block::blocks::beehive::BeehiveBlock;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::sync::{Arc, LazyLock, Mutex, atomic::Ordering};

use pumpkin_data::{
    Block, BlockState, BlockStateId, attributes::Attributes, damage::DamageType,
    entity::EntityType, fluid::Fluid, item_stack::ItemStack, particle::Particle, sound::Sound,
};
use pumpkin_protocol::java::client::play::CAddEntityMotion;
use pumpkin_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_world::world::BlockAccessor;
use rand::seq::SliceRandom;

use crate::{
    block::{
        ExplodeArgs, ExplosionRemoval, blocks::infested::InfestedBlock, finish_loot, roll_loot,
    },
    entity::{Entity, EntityBase, item::ItemEntity, projectile::is_redirectable, tnt::TNTEntity},
    world::loot::LootContextParameters,
};

use super::{BlockFlags, World};

mod block_cache;
mod damage_calculator;
mod level;

use block_cache::ExplosionChunks;
pub use damage_calculator::{
    DefaultExplosionDamageCalculator, ExplosionDamageCalculator, SimpleExplosionDamageCalculator,
};

/// Defines the type of explosion interaction with the world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplosionInteraction {
    None,
    Block,
    Mob,
    Tnt,
    Trigger,
}

/// Defines how an explosion interacts with blocks in the world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockInteraction {
    /// Keeps blocks intact (no block damage, no drops).
    Keep,
    /// Destroys blocks and drops 100% of items without decay.
    Destroy,
    /// Destroys blocks and applies loot decay based on explosion radius.
    DestroyWithDecay,
    /// Triggers block effects without destroying them.
    TriggerBlock,
}

fn is_wind_charge(entity_type: &EntityType) -> bool {
    entity_type == &EntityType::WIND_CHARGE || entity_type == &EntityType::BREEZE_WIND_CHARGE
}

/// Precomputed `(dir_x * 0.3, dir_y * 0.3, dir_z * 0.3)` step vectors for the 1,352 shell rays
/// of vanilla `ServerExplosion.calculateExplodedPositions`.
static EXPLOSION_RAY_STEPS: LazyLock<Vec<[f64; 3]>> = LazyLock::new(|| {
    let mut steps = Vec::with_capacity(1352);
    for x in 0..16 {
        for y in 0..16 {
            for z in 0..16 {
                if x > 0 && x < 15 && y > 0 && y < 15 && z > 0 && z < 15 {
                    continue;
                }
                let dx = f64::from(x) / 7.5 - 1.0;
                let dy = f64::from(y) / 7.5 - 1.0;
                let dz = f64::from(z) / 7.5 - 1.0;
                let length = (dx * dx + dy * dy + dz * dz).sqrt();
                steps.push([(dx / length) * 0.3, (dy / length) * 0.3, (dz / length) * 0.3]);
            }
        }
    }
    steps
});

const RAY_TAG_EMPTY: u32 = 0;
const RAY_TAG_FREE: u32 = 1;
const RAY_TAG_RESISTS: u32 = 2;
const RAY_TAG_PROTECTED_RAIL: u32 = 3;
const RAY_ADDED_BIT: u32 = 1 << 2;
const RAY_STAMP_SHIFT: u32 = 3;

/// Per-explosion reusable cube cache storing resolved ray cell resistance and `added` state
/// across all 1,352 rays, avoiding repeated `BlockState`/`Fluid` lookups and `FxHashSet` hashing.
struct RayCubeCache {
    origin: [i32; 3],
    side: i32,
    pass: u32,
    stamps: Vec<u32>,
    costs: Vec<f32>,
    blocks: Vec<&'static Block>,
}

thread_local! {
    static REUSED_RAY_CACHE: RefCell<Option<RayCubeCache>> = const { RefCell::new(None) };
}

impl RayCubeCache {
    const MAX_SIDE: i32 = 33;

    fn take_or_new(center: Vector3<f64>, radius: i32) -> Option<Self> {
        let side = 2 * radius + 1;
        if !(1..=Self::MAX_SIDE).contains(&side) {
            return None;
        }
        let origin = [
            center.x.floor() as i32 - radius,
            center.y.floor() as i32 - radius,
            center.z.floor() as i32 - radius,
        ];
        let needed = (side * side * side) as usize;
        if let Some(mut cached) =
            REUSED_RAY_CACHE.with(|cell| cell.try_borrow_mut().ok().and_then(|mut g| g.take()))
            && cached.stamps.len() == needed
        {
            cached.origin = origin;
            cached.side = side;
            cached.next_pass();
            return Some(cached);
        }
        Some(Self {
            origin,
            side,
            pass: 1,
            stamps: vec![0; needed],
            costs: vec![0.0; needed],
            blocks: vec![&Block::AIR; needed],
        })
    }

    fn return_to_tls(self) {
        REUSED_RAY_CACHE.with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                *guard = Some(self);
            }
        });
    }

    fn next_pass(&mut self) {
        self.pass = self.pass.wrapping_add(1);
        if self.pass == 0 || self.pass >= (1u32 << (32 - RAY_STAMP_SHIFT)) {
            self.stamps.fill(0);
            self.pass = 1;
        }
    }

    #[inline]
    const fn index(&self, bx: i32, by: i32, bz: i32) -> Option<usize> {
        let dx = bx - self.origin[0];
        let dy = by - self.origin[1];
        let dz = bz - self.origin[2];
        let side = self.side;
        if (dx as u32) < (side as u32)
            && (dy as u32) < (side as u32)
            && (dz as u32) < (side as u32)
        {
            Some(((dy * side + dz) * side + dx) as usize)
        } else {
            None
        }
    }
}

/// Fast non-cryptographic xorshift64* generator for per-ray random lengths in `[0.0, 1.0)`.
struct FastRayRng(u64);

impl FastRayRng {
    #[inline]
    fn new() -> Self {
        let seed = rand::random::<u64>();
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    #[inline]
    fn next_f32(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        let bits = x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40;
        (bits as f32) * (1.0 / 16_777_216.0)
    }
}

/// How a block slows a ray down.
#[derive(Clone, Copy)]
enum RayResistance {
    /// Air without fluid: the ray only pays its step and never explodes it.
    Empty,
    /// A block the calculator gives no resistance: free, but it can explode.
    Free,
    Resists(f32),
}

/// What a ray learned about the block it is in, reused while its steps stay in that block.
struct RayCell {
    pos: BlockPos,
    block: &'static Block,
    resistance: RayResistance,
    protects_rail: bool,
    /// Already in the exploded positions, from an earlier step of this ray.
    added: bool,
}

pub struct Explosion<'a> {
    power: f32,
    pos: Vector3<f64>,
    block_interaction: BlockInteraction,
    damage_calculator: Option<Arc<dyn ExplosionDamageCalculator>>,
    preserve_rails: bool,
    source: Option<&'a dyn EntityBase>,
    /// The entity credited with the explosion when it isn't the source itself.
    indirect_source: Option<Arc<dyn EntityBase>>,
    source_is_indirect: bool,
    damage_type: Option<DamageType>,
    small_particle: Particle,
    large_particle: Particle,
    sound: Sound,
    from_wind_charge: bool,
    pending_spawns: Mutex<Option<Vec<Arc<dyn EntityBase>>>>,
}

impl<'a> Explosion<'a> {
    #[must_use]
    pub const fn new(power: f32, pos: Vector3<f64>, block_interaction: BlockInteraction) -> Self {
        Self {
            power,
            pos,
            block_interaction,
            damage_calculator: None,
            preserve_rails: false,
            source: None,
            indirect_source: None,
            source_is_indirect: false,
            damage_type: None,
            small_particle: Particle::Explosion,
            large_particle: Particle::ExplosionEmitter,
            sound: Sound::EntityGenericExplode,
            from_wind_charge: false,
            pending_spawns: Mutex::new(None),
        }
    }

    /// Queues an entity spawned during block destruction (such as chain-ignited TNT) so all
    /// entities from this explosion enter `world.entities` in one batched RCU swap.
    pub(crate) fn queue_spawn(&self, world: &Arc<World>, entity: Arc<dyn EntityBase>) {
        let mut guard = self
            .pending_spawns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(batch) = guard.as_mut() {
            batch.push(entity);
        } else {
            drop(guard);
            world.spawn_entity(entity);
        }
    }

    #[must_use]
    pub fn with_damage_calculator(
        mut self,
        calculator: Arc<dyn ExplosionDamageCalculator>,
    ) -> Self {
        self.damage_calculator = Some(calculator);
        self
    }

    #[must_use]
    pub const fn preserving_rails(mut self) -> Self {
        self.preserve_rails = true;
        self
    }

    /// Sets the entity that exploded and who gets the credit for it:
    /// primed TNT credits whoever lit it, a living entity itself and a projectile its living owner.
    #[must_use]
    pub fn with_source(mut self, source: &'a dyn EntityBase) -> Self {
        self.source = Some(source);
        self.source_is_indirect = source.get_living_entity().is_some();
        self.indirect_source = if self.source_is_indirect {
            None
        } else {
            Self::source_owner(source)
        };
        self
    }

    /// The living owner of primed TNT or a projectile, independent of damage credit.
    pub(crate) fn source_owner(source: &dyn EntityBase) -> Option<Arc<dyn EntityBase>> {
        let world = source.get_entity().world.load();
        let owner = source.cast_any().downcast_ref::<TNTEntity>().map_or_else(
            || {
                source
                    .get_projectile_owner()
                    .and_then(|owner| owner.get(&world))
            },
            |tnt| tnt.owner.get(&world),
        );
        owner.filter(|owner| owner.get_living_entity().is_some())
    }

    /// Credits the explosion to `cause` instead of the source's owner, for sources that pass their own damage source.
    #[must_use]
    pub fn with_indirect_source(mut self, cause: Option<Arc<dyn EntityBase>>) -> Self {
        self.source_is_indirect = false;
        self.indirect_source = cause;
        self
    }

    #[must_use]
    pub const fn with_damage_type(mut self, damage_type: DamageType) -> Self {
        self.damage_type = Some(damage_type);
        self
    }

    #[must_use]
    pub const fn center(&self) -> Vector3<f64> {
        self.pos
    }

    #[must_use]
    pub const fn power(&self) -> f32 {
        self.power
    }

    #[must_use]
    pub const fn source(&self) -> Option<&'a dyn EntityBase> {
        self.source
    }

    #[must_use]
    pub fn indirect_source(&self) -> Option<&dyn EntityBase> {
        if self.source_is_indirect {
            self.source
        } else {
            self.indirect_source.as_deref()
        }
    }

    /// Credited explosions with a source deal `player_explosion` damage, which changes the death message.
    #[must_use]
    pub fn damage_type(&self) -> DamageType {
        self.damage_type.unwrap_or(
            if self.source.is_some() && self.indirect_source().is_some() {
                DamageType::PLAYER_EXPLOSION
            } else {
                DamageType::EXPLOSION
            },
        )
    }

    #[must_use]
    pub const fn with_particles_and_sound(
        mut self,
        small_particle: Particle,
        large_particle: Particle,
        sound: Sound,
    ) -> Self {
        self.small_particle = small_particle;
        self.large_particle = large_particle;
        self.sound = sound;
        self
    }

    #[must_use]
    pub const fn from_wind_charge(mut self) -> Self {
        self.from_wind_charge = true;
        self
    }

    /// Mirrors `ServerExplosion.isSmall`.
    #[must_use]
    pub const fn is_small(&self) -> bool {
        self.power < 2.0 || matches!(self.block_interaction, BlockInteraction::Keep)
    }

    #[must_use]
    pub fn can_trigger_blocks(&self, world: &World) -> bool {
        self.block_interaction == BlockInteraction::TriggerBlock
            && (self.source.is_none_or(|source| {
                source.get_entity().entity_type != &EntityType::BREEZE_WIND_CHARGE
            }) || world.level_info.load().game_rules.mob_griefing)
    }

    #[must_use]
    pub const fn destroys_blocks(&self) -> bool {
        matches!(
            self.block_interaction,
            BlockInteraction::Destroy | BlockInteraction::DestroyWithDecay
        )
    }

    pub(crate) fn should_affect_blocklike_entities(&self, world: &World) -> bool {
        !self
            .source
            .is_some_and(|source| is_wind_charge(source.get_entity().entity_type))
            && (world.level_info.load().game_rules.mob_griefing || self.destroys_blocks())
    }

    #[must_use]
    pub const fn particle(&self) -> Particle {
        if self.is_small() {
            self.small_particle
        } else {
            self.large_particle
        }
    }

    #[must_use]
    pub const fn sound(&self) -> Sound {
        self.sound
    }

    fn protects_rail(&self, world: &World, pos: &BlockPos, block: &Block) -> bool {
        self.preserve_rails && (Self::is_rail(block) || Self::is_rail(world.get_block(&pos.up())))
    }

    fn is_rail(block: &Block) -> bool {
        block.id == Block::RAIL.id
            || block.id == Block::POWERED_RAIL.id
            || block.id == Block::DETECTOR_RAIL.id
            || block.id == Block::ACTIVATOR_RAIL.id
    }

    /// Vanilla `calculateExplodedPositions`, shuffled like `interactWithBlocks`.
    fn get_blocks_to_destroy(&self, world: &World, blocks: &ExplosionChunks<'_>) -> Vec<BlockPos> {
        if self.power <= 0.0 {
            return Vec::new();
        }
        let max_steps = (f64::from(self.power) * 1.3 / 0.225_000_01).ceil() as i32;
        let max_reach = (f64::from(max_steps) * 0.3).ceil() as i32 + 1;
        let cx = self.pos.x.floor() as i32;
        let cy = self.pos.y.floor() as i32;
        let cz = self.pos.z.floor() as i32;
        if blocks.is_box_all_air(
            cx - max_reach,
            cy - max_reach,
            cz - max_reach,
            cx + max_reach,
            cy + max_reach,
            cz + max_reach,
        ) {
            return Vec::new();
        }

        // TODO: vanilla rolls from `level.random`; same odds, not seed-reproducible.
        let mut rng = FastRayRng::new();
        let mut positions = self.exploded_positions_vec(world, blocks, || rng.next_f32());
        if positions.len() > 1 {
            // TODO: vanilla shuffles with `level.random`, same odds, not seed-reproducible.
            positions.shuffle(&mut rand::rng());
        }
        positions
    }

    /// The ray march of `calculateExplodedPositions`; `ray_roll` gives each ray's random draw.
    ///
    /// A ray takes steps of 0.3, about three per block. A step in the block the previous step
    /// was in costs what that one did (blocks don't change while rays march), so the block,
    /// its fluid and its resistance are read once per block, not once per step, as in Horizon.
    #[cfg_attr(not(test), expect(dead_code))]
    fn exploded_positions(
        &self,
        world: &World,
        blocks: &ExplosionChunks<'_>,
        ray_roll: impl FnMut() -> f32,
    ) -> FxHashSet<BlockPos> {
        self.exploded_positions_vec(world, blocks, ray_roll)
            .into_iter()
            .collect()
    }

    #[expect(clippy::too_many_lines)]
    fn exploded_positions_vec(
        &self,
        world: &World,
        blocks: &ExplosionChunks<'_>,
        mut ray_roll: impl FnMut() -> f32,
    ) -> Vec<BlockPos> {
        let mut positions = Vec::new();
        let mut overflow_positions: Option<FxHashSet<BlockPos>> = None;

        let default_calc = DefaultExplosionDamageCalculator;
        let has_custom_calc = self.damage_calculator.is_some();
        let calc: &dyn ExplosionDamageCalculator = match &self.damage_calculator {
            Some(c) => c.as_ref(),
            None => &default_calc,
        };
        blocks.next_pass();

        let min_y = world.get_bottom_y();
        let max_y = world.get_top_y();
        let max_steps = (f64::from(self.power) * 1.3 / 0.225_000_01).ceil() as i32;
        let max_reach = (f64::from(max_steps) * 0.3).ceil() as i32 + 1;
        let mut ray_cache = RayCubeCache::take_or_new(self.pos, max_reach);
        let ray_steps = EXPLOSION_RAY_STEPS.as_slice();

        for &[step_x, step_y, step_z] in ray_steps {
            let mut pos_x = self.pos.x;
            let mut pos_y = self.pos.y;
            let mut pos_z = self.pos.z;

            let random_val = ray_roll();
            let mut h = self.power * random_val.mul_add(0.6, 0.7);
            let mut fallback_cell: Option<RayCell> = None;

            while h > 0.0 {
                let bx = pos_x.floor() as i32;
                let by = pos_y.floor() as i32;
                let bz = pos_z.floor() as i32;

                if by < min_y || by > max_y || !(-30_000_000..30_000_000).contains(&bx) || !(-30_000_000..30_000_000).contains(&bz) {
                    break;
                }

                if let Some(cache) = ray_cache.as_mut()
                    && let Some(idx) = cache.index(bx, by, bz)
                {
                    let pass_bits = cache.pass << RAY_STAMP_SHIFT;
                    let mut entry = cache.stamps[idx];
                    if (entry >> RAY_STAMP_SHIFT) != cache.pass {
                        let block_pos = BlockPos::new(bx, by, bz);
                        let cell = self.explosion_cell(world, blocks, calc, block_pos);
                        let (tag, cost) = match cell.resistance {
                            RayResistance::Empty => (RAY_TAG_EMPTY, 0.0),
                            RayResistance::Free => {
                                if cell.protects_rail {
                                    (RAY_TAG_PROTECTED_RAIL, 0.0)
                                } else {
                                    (RAY_TAG_FREE, 0.0)
                                }
                            }
                            RayResistance::Resists(r) => {
                                let c = (r + 0.3) * 0.3;
                                if cell.protects_rail {
                                    (RAY_TAG_PROTECTED_RAIL, c)
                                } else {
                                    (RAY_TAG_RESISTS, c)
                                }
                            }
                        };
                        entry = pass_bits | tag;
                        cache.stamps[idx] = entry;
                        cache.costs[idx] = cost;
                        cache.blocks[idx] = cell.block;
                    }

                    let tag = entry & 0b11;
                    if tag != RAY_TAG_EMPTY {
                        if tag == RAY_TAG_RESISTS || tag == RAY_TAG_PROTECTED_RAIL {
                            h -= cache.costs[idx];
                        }
                        if h > 0.0 && (entry & RAY_ADDED_BIT) == 0 && tag != RAY_TAG_PROTECTED_RAIL
                        {
                            let block_pos = BlockPos::new(bx, by, bz);
                            if !has_custom_calc
                                || calc.should_block_explode(
                                    self,
                                    world,
                                    &block_pos,
                                    cache.blocks[idx],
                                    h,
                                )
                            {
                                cache.stamps[idx] = entry | RAY_ADDED_BIT;
                                positions.push(block_pos);
                            }
                        }
                    }
                } else {
                    let block_pos = BlockPos::new(bx, by, bz);
                    if fallback_cell
                        .as_ref()
                        .is_some_and(|cell| cell.pos != block_pos)
                    {
                        fallback_cell = None;
                    }
                    let cell = fallback_cell.get_or_insert_with(|| {
                        self.explosion_cell(world, blocks, calc, block_pos)
                    });

                    if !matches!(cell.resistance, RayResistance::Empty) {
                        if let RayResistance::Resists(resistance) = cell.resistance {
                            h -= (resistance + 0.3) * 0.3;
                        }

                        if h > 0.0
                            && !cell.added
                            && !cell.protects_rail
                            && (!has_custom_calc
                                || calc.should_block_explode(self, world, &block_pos, cell.block, h))
                        {
                            let set = overflow_positions.get_or_insert_with(FxHashSet::default);
                            if set.insert(block_pos) {
                                positions.push(block_pos);
                            }
                            cell.added = true;
                        }
                    }
                }

                pos_x += step_x;
                pos_y += step_y;
                pos_z += step_z;
                h -= 0.225_000_01;
            }
        }

        if let Some(cache) = ray_cache {
            cache.return_to_tls();
        }
        positions
    }

    /// Reads the block a ray step is in: its resistance to this explosion and whether the
    /// rails rule spares it.
    fn explosion_cell(
        &self,
        world: &World,
        blocks: &ExplosionChunks<'_>,
        calc: &dyn ExplosionDamageCalculator,
        block_pos: BlockPos,
    ) -> RayCell {
        let state_id = blocks.state_id(&block_pos);
        if state_id == BlockStateId::AIR {
            return RayCell {
                pos: block_pos,
                block: &Block::AIR,
                resistance: RayResistance::Empty,
                protects_rail: false,
                added: false,
            };
        }
        let (block, state) = BlockState::from_id_with_block(state_id);
        let (_fluid, fluid_state) = Fluid::fluid_state_of(state_id);

        if state.is_air() && fluid_state.is_empty {
            return RayCell {
                pos: block_pos,
                block,
                resistance: RayResistance::Empty,
                protects_rail: false,
                added: false,
            };
        }

        let protects_rail = self.protects_rail(world, &block_pos, block);
        let resistance = if protects_rail {
            Some(0.0)
        } else {
            calc.get_block_explosion_resistance(self, world, &block_pos, block, &fluid_state)
        };

        // The exploding entity adjusts resistance
        // unless the explosion brought its own calculator.
        let resistance = match (self.source, &self.damage_calculator) {
            (Some(source), None) => {
                resistance.map(|r| source.get_block_explosion_resistance(block, r))
            }
            _ => resistance,
        };
        RayCell {
            pos: block_pos,
            block,
            resistance: resistance.map_or(RayResistance::Free, RayResistance::Resists),
            protects_rail,
            added: false,
        }
    }

    #[expect(clippy::too_many_lines)]
    fn damage_entities(&self, world: &Arc<World>, blocks: &ExplosionChunks<'_>) {
        // Explosion is too small
        if self.power < 1.0e-5 {
            return;
        }

        let radius = self.power as f64 * 2.0;
        let min_x = (self.pos.x - radius - 1.0).floor() as i32;
        let max_x = (self.pos.x + radius + 1.0).floor() as i32;
        let min_y = (self.pos.y - radius - 1.0).floor() as i32;
        let max_y = (self.pos.y + radius + 1.0).floor() as i32;
        let min_z = (self.pos.z - radius - 1.0).floor() as i32;
        let max_z = (self.pos.z + radius + 1.0).floor() as i32;

        let search_box = BoundingBox::new(
            Vector3::new(min_x as f64, min_y as f64, min_z as f64),
            Vector3::new(max_x as f64, max_y as f64, max_z as f64),
        );

        let default_calc = DefaultExplosionDamageCalculator;
        let calc: &dyn ExplosionDamageCalculator = match &self.damage_calculator {
            Some(c) => c.as_ref(),
            None => &default_calc,
        };

        let source_id = self.source.map(|source| source.get_entity().entity_id);
        let radius_sq = radius * radius;
        let all_air_box =
            blocks.is_box_all_air(min_x - 1, min_y - 1, min_z - 1, max_x + 1, max_y + 1, max_z + 1);
        let mut sphere_entities = Vec::new();
        let entities = world.entities.load();
        world.entity_index.collect_entities_in_sphere(
            &entities,
            &search_box,
            &self.pos,
            radius_sq,
            source_id,
            &mut sphere_entities,
        );
        drop(entities);
        let mut candidates = Vec::with_capacity(sphere_entities.len());
        let mut unique_boxes: Vec<BoundingBox> = Vec::new();
        let mut box_to_idx: FxHashMap<[u64; 6], usize> = FxHashMap::default();

        let mut push_candidate = |entity_base: Arc<dyn EntityBase>, dist_sq: f64| {
            let entity = entity_base.get_entity();
            crate::world::entity_islands::check_reached(entity.entity_id);
            if entity_base.ignore_explosion(self, world) || entity_base.is_spectator() {
                return;
            }
            let distance = dist_sq.sqrt() / radius;
            let should_damage = calc.should_damage_entity(self, entity_base.as_ref());
            let knockback_multiplier =
                f64::from(calc.get_knockback_multiplier(entity_base.as_ref()));

            let exposure_slot = if !should_damage && knockback_multiplier == 0.0 {
                None
            } else {
                let bbox = entity.bounding_box.load();
                let key = Self::bbox_cache_key(&bbox);
                if all_air_box {
                    let valid = (bbox.max.x - bbox.min.x) * 2.0 + 1.0 > 0.0
                        && (bbox.max.y - bbox.min.y) * 2.0 + 1.0 > 0.0
                        && (bbox.max.z - bbox.min.z) * 2.0 + 1.0 > 0.0;
                    Some((usize::from(valid), key))
                } else {
                    let idx = *box_to_idx.entry(key).or_insert_with(|| {
                        let next = unique_boxes.len();
                        unique_boxes.push(bbox);
                        next
                    });
                    Some((idx, key))
                }
            };
            candidates.push((
                entity_base,
                distance,
                should_damage,
                knockback_multiplier,
                exposure_slot,
            ));
        };

        for (entity_base, dist_sq) in sphere_entities {
            push_candidate(entity_base, dist_sq);
        }
        let players = world.players.load();
        if !players.is_empty() {
            world
                .entity_index
                .visit_players_in_box(&players, &search_box, |player| {
                    let base = player.get_entity();
                    if base.is_removed() || source_id == Some(base.entity_id) {
                        return;
                    }
                    let dist_sq = base.pos.load().squared_distance_to_vec(&self.pos);
                    if dist_sq <= radius_sq {
                        push_candidate(Arc::clone(player) as Arc<dyn EntityBase>, dist_sq);
                    }
                });
        }
        drop(players);

        if candidates.is_empty() {
            return;
        }

        // Precompute exact exposures against the shared lock-free `ExplosionChunks` block cache,
        // deduplicated by exact AABB (Paper `BlockDensityCache`) and parallelized for large blasts.
        let mut last_epoch = world.block_mutation_epoch.load(Ordering::Relaxed);
        let precomputed_exposures: Vec<f64> = if all_air_box {
            Vec::new()
        } else if unique_boxes.len() >= 16 {
            unique_boxes
                .par_iter()
                .map(|bbox| f64::from(Self::calculate_exposure_cached(&self.pos, *bbox, blocks)))
                .collect()
        } else {
            unique_boxes
                .iter()
                .map(|bbox| f64::from(Self::calculate_exposure_cached(&self.pos, *bbox, blocks)))
                .collect()
        };
        let mut epoch_dirty = false;
        let mut live_density_cache: FxHashMap<[u64; 6], f64> = FxHashMap::default();

        for (entity_base, distance, should_damage, knockback_multiplier, exposure_slot) in
            candidates
        {
            let entity = entity_base.get_entity();
            let exposure = match exposure_slot {
                None => 0.0,
                Some((idx, key)) => {
                    let cur_epoch = world.block_mutation_epoch.load(Ordering::Relaxed);
                    if cur_epoch != last_epoch {
                        epoch_dirty = true;
                        last_epoch = cur_epoch;
                        blocks.next_pass();
                        live_density_cache.clear();
                    }
                    if epoch_dirty {
                        *live_density_cache.entry(key).or_insert_with(|| {
                            f64::from(Self::calculate_exposure(&self.pos, entity, blocks))
                        })
                    } else if all_air_box {
                        if idx == 1 { 1.0 } else { 0.0 }
                    } else {
                        precomputed_exposures[idx]
                    }
                }
            };

            // No exposure still deals the formula's flat 1 damage, like vanilla.
            if should_damage
                && self
                    .source
                    .is_none_or(|source| source.do_teams_allow_damage(entity_base.as_ref()))
            {
                let damage =
                    calc.get_entity_damage_amount(self, entity_base.as_ref(), exposure as f32);
                entity_base.damage_with_context(
                    entity_base.as_ref(),
                    damage,
                    self.damage_type(),
                    None,
                    self.source,
                    self.indirect_source(),
                );
            }

            // Calculate and apply knockback
            let dir_pos = if entity.entity_type == &EntityType::TNT {
                entity.pos.load()
            } else {
                entity.get_eye_pos()
            };
            let direction = (dir_pos - self.pos).normalize();

            // Vanilla's `RangedAttribute` keeps this in 0..=1, Pumpkin's attribute values are unclamped.
            let knockback_resistance = entity_base.get_living_entity().map_or(0.0, |living| {
                living
                    .get_attribute_value(&Attributes::EXPLOSION_KNOCKBACK_RESISTANCE)
                    .clamp(0.0, 1.0)
            });
            let knockback_power =
                (1.0 - distance) * exposure * knockback_multiplier * (1.0 - knockback_resistance);
            let knockback = direction * knockback_power;
            // Vanilla `isPushedByExplosions`: passengers and creative flyers get no knockback.
            // Wind charges ignore the impulse but still participate in owner redirection.
            let pushed = entity_base.accepts_push_impulses()
                && !is_wind_charge(entity.entity_type)
                && !entity.has_vehicle()
                && !entity_base
                    .get_player()
                    .is_some_and(|player| player.is_creative() && player.is_flying());
            if pushed {
                // A living entity's goes through `EntityKnockbackEvent`
                let knockback = if entity_base.get_living_entity().is_some() {
                    entity.fire_knockback_events(knockback_power, knockback, None)
                } else {
                    Some(knockback)
                };
                if let Some(knockback) = knockback
                    && entity_base.accepts_push_impulses()
                {
                    Self::push(entity_base.as_ref(), knockback);
                }
            }

            self.on_explosion_hit(entity_base.as_ref());
        }
    }

    /// A player moves what it controls itself, so it gets the impulse to add instead.
    fn push(entity_base: &dyn EntityBase, knockback: Vector3<f64>) {
        let controller = entity_base.get_controlling_passenger();
        let controller = controller.as_deref().unwrap_or(entity_base);
        let entity = entity_base.get_entity();
        if let Some(player) = controller.get_player()
            && player.client.java_version() >= JavaMinecraftVersion::V_26_4
        {
            player
                .try_send_client_packet(&CAddEntityMotion::new(entity.entity_id.into(), knockback));
        } else {
            entity.add_velocity(knockback);
        }
    }

    /// A redirectable projectile now belongs to whoever caused the explosion, and a player remembers the
    /// impulse for fall damage.
    fn on_explosion_hit(&self, entity_base: &dyn EntityBase) {
        if is_redirectable(entity_base.get_entity())
            && let Some(owner) = entity_base.get_projectile_owner()
        {
            owner.set_uuid(
                self.indirect_source()
                    .map(|cause| cause.get_entity().entity_uuid),
            );
        } else if let Some(player) = entity_base.get_player() {
            // Vanilla `ServerPlayer.onExplosionHit`: wind-charge explosions skip fall damage.
            player
                .living_entity
                .set_ignore_fall_damage_from_current_impulse(
                    self.from_wind_charge,
                    player.position(),
                );
        }
    }

    #[inline]
    const fn bbox_cache_key(bbox: &BoundingBox) -> [u64; 6] {
        [
            bbox.min.x.to_bits(),
            bbox.min.y.to_bits(),
            bbox.min.z.to_bits(),
            bbox.max.x.to_bits(),
            bbox.max.y.to_bits(),
            bbox.max.z.to_bits(),
        ]
    }

    fn calculate_exposure(
        explosion_pos: &Vector3<f64>,
        entity: &Entity,
        blocks: &(impl BlockAccessor + ?Sized),
    ) -> f32 {
        Self::calculate_exposure_for_box(explosion_pos, entity.bounding_box.load(), blocks)
    }

    /// Exact exposure calculation accelerated by `ExplosionChunks` section air masks and
    /// cached block states: skips all 27 DDA raycasts when the padded enclosing block box
    /// contains only air.
    fn calculate_exposure_cached(
        explosion_pos: &Vector3<f64>,
        bbox: BoundingBox,
        blocks: &ExplosionChunks<'_>,
    ) -> f32 {
        let step_x = 1.0 / ((bbox.max.x - bbox.min.x) * 2.0 + 1.0);
        let step_y = 1.0 / ((bbox.max.y - bbox.min.y) * 2.0 + 1.0);
        let step_z = 1.0 / ((bbox.max.z - bbox.min.z) * 2.0 + 1.0);
        if step_x < 0.0 || step_y < 0.0 || step_z < 0.0 {
            return 0.0;
        }
        let offset_x = (1.0 - (1.0 / step_x).floor() * step_x) / 2.0;
        let offset_z = (1.0 - (1.0 / step_z).floor() * step_z) / 2.0;
        let min_bx = (bbox.min.x + offset_x).min(explosion_pos.x).floor() as i32 - 1;
        let max_bx = (bbox.max.x + offset_x).max(explosion_pos.x).floor() as i32 + 1;
        let min_by = bbox.min.y.min(explosion_pos.y).floor() as i32 - 1;
        let max_by = bbox.max.y.max(explosion_pos.y).floor() as i32 + 1;
        let min_bz = (bbox.min.z + offset_z).min(explosion_pos.z).floor() as i32 - 1;
        let max_bz = (bbox.max.z + offset_z).max(explosion_pos.z).floor() as i32 + 1;
        if blocks.is_box_all_air(min_bx, min_by, min_bz, max_bx, max_by, max_bz) {
            return 1.0;
        }
        let dx = i64::from(max_bx) - i64::from(min_bx) + 1;
        let dy = i64::from(max_by) - i64::from(min_by) + 1;
        let dz = i64::from(max_bz) - i64::from(min_bz) + 1;
        if dx * dy * dz <= 64 {
            let mut all_air = true;
            'check: for by in min_by..=max_by {
                for bz in min_bz..=max_bz {
                    for bx in min_bx..=max_bx {
                        if blocks.state_id(&BlockPos::new(bx, by, bz)) != BlockStateId::AIR {
                            all_air = false;
                            break 'check;
                        }
                    }
                }
            }
            if all_air {
                return 1.0;
            }
        }
        Self::calculate_exposure_for_box(explosion_pos, bbox, blocks)
    }

    fn calculate_exposure_for_box(
        explosion_pos: &Vector3<f64>,
        bbox: BoundingBox,
        blocks: &(impl BlockAccessor + ?Sized),
    ) -> f32 {

        let step_x = 1.0 / ((bbox.max.x - bbox.min.x) * 2.0 + 1.0);
        let step_y = 1.0 / ((bbox.max.y - bbox.min.y) * 2.0 + 1.0);
        let step_z = 1.0 / ((bbox.max.z - bbox.min.z) * 2.0 + 1.0);

        if step_x < 0.0 || step_y < 0.0 || step_z < 0.0 {
            return 0.0;
        }

        let offset_x = (1.0 - (1.0 / step_x).floor() * step_x) / 2.0;
        let offset_z = (1.0 - (1.0 / step_z).floor() * step_z) / 2.0;

        let mut visible_points = 0;
        let mut total_points = 0;

        let mut k = 0.0;
        while k <= 1.0 {
            let mut l = 0.0;
            while l <= 1.0 {
                let mut m = 0.0;
                while m <= 1.0 {
                    let n = bbox.min.x + (bbox.max.x - bbox.min.x) * k;
                    let o = bbox.min.y + (bbox.max.y - bbox.min.y) * l;
                    let p = bbox.min.z + (bbox.max.z - bbox.min.z) * m;

                    let vec3d = Vector3::new(n + offset_x, o, p + offset_z);

                    if pumpkin_world::clip::clip(
                        blocks,
                        &pumpkin_world::clip::ClipContext::new(
                            vec3d,
                            *explosion_pos,
                            pumpkin_world::clip::ClipBlock::Collider,
                            pumpkin_world::clip::ClipFluid::None,
                        ),
                    )
                    .is_miss
                    {
                        visible_points += 1;
                    }

                    total_points += 1;
                    m += step_z;
                }
                l += step_y;
            }
            k += step_x;
        }

        if total_points == 0 {
            return 0.0;
        }

        visible_points as f32 / total_points as f32
    }

    /// Vanilla `ServerExplosion.explode`: returns the count of affected positions, also for `Keep`.
    pub fn explode(&self, world: &Arc<World>) -> u32 {
        self.explode_inner(world).unwrap_or(0)
    }

    fn fire_entity_explode_event(
        &self,
        world: &Arc<World>,
        blocks: Vec<BlockPos>,
    ) -> Option<Vec<BlockPos>> {
        let Some(source) = self.source else {
            return Some(blocks);
        };
        let Some(server) = world.server.upgrade() else {
            return Some(blocks);
        };
        let yield_rate = if self.power > 0.0 {
            1.0 / self.power
        } else {
            1.0
        };
        let event = server.plugin_manager.fire_blocking(
            &server,
            crate::plugin::api::events::entity::entity_explode::EntityExplodeEvent::new(
                world.clone(),
                source.get_entity().entity_id,
                self.pos,
                yield_rate,
                blocks,
            ),
        );
        (!event.cancelled).then_some(event.affected_blocks)
    }

    fn fire_block_explode_event(
        &self,
        world: &Arc<World>,
        blocks: Vec<BlockPos>,
    ) -> Option<Vec<BlockPos>> {
        let Some(server) = world.server.upgrade() else {
            return Some(blocks);
        };
        let center_pos = BlockPos::floored(self.pos.x, self.pos.y, self.pos.z);
        let yield_rate = if self.power > 0.0 {
            1.0 / self.power
        } else {
            1.0
        };
        let event = server.plugin_manager.fire_blocking(
            &server,
            crate::plugin::api::events::block::block_explode::BlockExplodeEvent::new(
                world.clone(),
                center_pos,
                yield_rate,
                blocks,
            ),
        );
        (!event.cancelled).then_some(event.affected_blocks)
    }

    fn trigger_blocks(&self, world: &Arc<World>, blocks: &[BlockPos]) {
        for pos in blocks {
            // Vanilla `interactWithBlocks` reads the live state.
            let block = world.get_block(pos);
            if let Some(pumpkin_block) = world.block_registry.get_pumpkin_block(block.id) {
                pumpkin_block.explode(ExplodeArgs {
                    world,
                    block,
                    position: pos,
                    explosion: self,
                });
            }
        }
    }

    /// Runs the explosion, returning `None` if cancelled by a plugin explosion event.
    #[expect(clippy::too_many_lines)]
    pub(crate) fn explode_inner(&self, world: &Arc<World>) -> Option<u32> {
        // Vanilla collects the positions before `hurtEntities`: a crystal set off by the damage
        // must not change which blocks this explosion breaks. `Keep` counts them too, for the packet.
        // Covers the rays (at most 1.74 × power long) and the entity search box (2 × power + 1).
        let chunks = ExplosionChunks::around(world, self.pos, f64::from(self.power) * 2.0 + 2.0);
        let candidate_blocks = self.get_blocks_to_destroy(world, &chunks);
        let blocks = if self.source.is_some() {
            self.fire_entity_explode_event(world, candidate_blocks)?
        } else {
            self.fire_block_explode_event(world, candidate_blocks)?
        };

        world.emit_game_event_with_context(
            pumpkin_data::game_event::GameEvent::Explode.name(),
            self.pos,
            &crate::world::game_event::GameEventContext::new(self.source, None),
        );
        self.damage_entities(world, &chunks);
        drop(chunks);

        let count = match self.block_interaction {
            BlockInteraction::Keep => blocks.len() as u32,
            BlockInteraction::TriggerBlock => {
                self.trigger_blocks(world, &blocks);
                blocks.len() as u32
            }
            BlockInteraction::Destroy | BlockInteraction::DestroyWithDecay => {
                let decay_drops = self.block_interaction == BlockInteraction::DestroyWithDecay;
                let base_params = LootContextParameters {
                    explosion_radius: decay_drops.then_some(self.power),
                    world_time: world.level_info.load().day_time as u64,
                    is_raining: Some(world.is_raining()),
                    is_thundering: Some(world.is_thundering()),
                    // Vanilla `THIS_ENTITY` is the explosion's direct source.
                    this_entity: self.source,
                    ..Default::default()
                };
                let mut drops: Vec<(BlockPos, ItemStack)> = Vec::new();
                *self
                    .pending_spawns
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Vec::new());

                for pos in &blocks {
                    // Vanilla reads the live state: updates from earlier blocks may have broken or replaced this one.
                    let (block, state) = world.get_block_and_state(pos);
                    if state.is_air() {
                        continue;
                    }
                    let pumpkin_block = world.block_registry.get_pumpkin_block(block.id);

                    // TODO vanilla `onExplosionHit`: blocks drop XP (`spawnAfterBreak`) when the indirect source is a player.
                    let drop_items =
                        pumpkin_block.is_none_or(|s| s.should_drop_items_on_explosion());
                    if drop_items
                        && !BeehiveBlock::evacuate_for_drop(world, pos, state.id, self.source, None)
                    {
                        continue;
                    }
                    let items = drop_items.then(|| {
                        let params = LootContextParameters {
                            block_state: Some(state),
                            // Vanilla `ORIGIN` is `Vec3.atCenterOf(pos)`.
                            position: Some(pos.to_centered_f64()),
                            ..base_params.clone()
                        };
                        roll_loot(world, block, &params)
                    });
                    let infested = block.id.host_by_infested().is_some();
                    let args = ExplodeArgs {
                        world,
                        block,
                        position: pos,
                        explosion: self,
                    };
                    let removal = pumpkin_block.map_or(ExplosionRemoval::Default, |behavior| {
                        behavior.remove_on_explosion(&args, state.id)
                    });
                    if matches!(removal, ExplosionRemoval::Skip) {
                        continue;
                    }
                    if infested
                        && world
                            .remove_block_before_loot(pos, state.id, BlockFlags::NOTIFY_ALL)
                            .is_none()
                    {
                        continue;
                    }
                    if let Some(items) = items {
                        for stack in finish_loot(world, block, pos, None, items) {
                            add_or_append_stack(&mut drops, stack, *pos);
                        }
                    }
                    if infested {
                        if drop_items {
                            InfestedBlock::spawn_after_break(world, pos, ItemStack::EMPTY);
                        }
                    } else if matches!(removal, ExplosionRemoval::Default) {
                        world.set_block_state(pos, BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
                    }
                    if block.has_block_entity() || is_screen_block(block) {
                        world.close_container_screens_at(pos);
                    }

                    if let Some(pumpkin_block) = pumpkin_block {
                        pumpkin_block.explode(args);
                    }
                }
                let mut spawned = self
                    .pending_spawns
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                    .unwrap_or_default();
                spawned.reserve(drops.len());
                for (pos, stack) in drops {
                    if let Some(item_entity) = world.build_drop_stack_entity(&pos, stack) {
                        spawned.push(item_entity);
                    }
                }
                if !spawned.is_empty() {
                    world.spawn_entities_batch(spawned);
                }
                // TODO: fire
                blocks.len() as u32
            }
        };
        Some(count)
    }
}

fn is_screen_block(block: &Block) -> bool {
    block == &Block::CRAFTING_TABLE
        || block == &Block::LOOM
        || block == &Block::CARTOGRAPHY_TABLE
        || block == &Block::GRINDSTONE
        || block == &Block::SMITHING_TABLE
        || block == &Block::STONECUTTER
        || block == &Block::ANVIL
        || block == &Block::CHIPPED_ANVIL
        || block == &Block::DAMAGED_ANVIL
        || block == &Block::ENCHANTING_TABLE
        || block == &Block::ENDER_CHEST
}

/// Vanilla `ServerExplosion.addOrAppendStack`: explosion drops merge into piles of up to 16
/// before they spawn, each pile at the first block that dropped it.
fn add_or_append_stack(
    drops: &mut Vec<(BlockPos, ItemStack)>,
    mut stack: ItemStack,
    pos: BlockPos,
) {
    // Vanilla reads an empty stack as air: it never merges and spawns nothing.
    if stack.is_empty() {
        return;
    }
    for (_, pile) in drops.iter_mut() {
        if ItemEntity::are_mergeable(pile, &stack) {
            ItemEntity::merge(pile, &mut stack, 16);
        }
        if stack.is_empty() {
            return;
        }
    }
    drops.push((pos, stack));
}

#[cfg(test)]
mod tests;
