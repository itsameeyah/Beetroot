use super::flowing_trait::FlowingFluid;
use super::form_from_fluid;
use crate::{
    block::{FluidMetadata, fluid::FluidBehaviour},
    entity::EntityBase,
    world::World,
};
use pumpkin_data::fluid::{Fluid, FluidState};
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{Block, BlockDirection, BlockStateId};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::tick::TickPriority;
use std::sync::Arc;

pub struct FlowingWater;

impl FluidMetadata for FlowingWater {
    fn ids() -> Box<[u16]> {
        [Fluid::WATER.id].into()
    }
}

impl FlowingWater {
    fn receive_neighbor_fluids(world: &Arc<World>, block_pos: &BlockPos) -> bool {
        if world.get_block(block_pos) != &Block::WATER {
            return true;
        }
        for dir in BlockDirection::horizontal() {
            if world.get_block(&block_pos.offset(dir.to_offset())) != &Block::BLUE_ICE {
                continue;
            }
            return form_from_fluid(world, block_pos, &Block::WATER, &Block::BRITTLE_ICE)
                .unwrap_or(false);
        }
        true
    }
}

impl FluidBehaviour for FlowingWater {
    fn placed(
        &self,
        world: &Arc<World>,
        fluid: &'static Fluid,
        state_id: BlockStateId,
        block_pos: &BlockPos,
        old_state_id: BlockStateId,
        _notify: bool,
    ) {
        if old_state_id != state_id && Self::receive_neighbor_fluids(world, block_pos) {
            world.schedule_fluid_tick(
                fluid,
                *block_pos,
                self.get_flow_speed(world),
                TickPriority::Normal,
            );
        }
    }

    fn on_scheduled_tick(&self, world: &Arc<World>, _fluid: &'static Fluid, block_pos: &BlockPos) {
        self.on_scheduled_tick_internal(world, self.fluid(), block_pos);
    }

    fn on_neighbor_update(
        &self,
        world: &Arc<World>,
        fluid: &'static Fluid,
        block_pos: &BlockPos,
        _notify: bool,
    ) {
        // Avoid rescheduling a fluid tick if one is already queued.
        if Self::receive_neighbor_fluids(world, block_pos)
            && !world.is_fluid_tick_scheduled(block_pos, fluid)
        {
            world.schedule_fluid_tick(
                fluid,
                *block_pos,
                self.get_flow_speed(world),
                TickPriority::Normal,
            );
        }
    }

    fn on_entity_collision(&self, entity: &dyn EntityBase) {
        entity.get_entity().extinguish();
    }

    fn can_be_replaced_with(
        &self,
        _fluid_state: &FluidState,
        incoming_fluid: &'static Fluid,
        direction: BlockDirection,
    ) -> bool {
        direction == BlockDirection::Down && !incoming_fluid.has_tag(&tag::Fluid::MINECRAFT_WATER)
    }
}

impl FlowingFluid for FlowingWater {
    fn fluid(&self) -> &'static Fluid {
        &Fluid::WATER
    }

    /// Determines if water can convert to source blocks based on game rules.
    fn can_convert_to_source(&self, world: &Arc<World>) -> bool {
        world.level_info.load().game_rules.water_source_conversion
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestServer;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_data::fluid::{Falling, FlowingFluidProperties, Level};
    use pumpkin_util::math::vector2::Vector2;
    use pumpkin_world::chunk::ChunkData;
    use pumpkin_world::world::BlockFlags;

    fn load_active_chunk(world: &Arc<World>) {
        let chunk = Vector2::new(0, 0);
        world
            .level
            .loaded_chunks
            .insert(chunk, ChunkData::empty_sync(0, 0));
        world
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(chunk);
    }

    #[tokio::test]
    async fn midair_water_source_flows_down_and_outward_while_falling_column_stays_straight() {
        let server = TestServer::new();
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        load_active_chunk(&world);

        // Build a flat stone floor at y = 60 and place a floating water source at (8, 64, 8).
        for x in 4..=12 {
            for z in 4..=12 {
                world.set_block_state(
                    &BlockPos::new(x, 60, z),
                    Block::STONE.default_state.id,
                    BlockFlags::NOTIFY_LISTENERS,
                );
            }
        }
        // Place solid blocks on North and East sides of the source (like a speedrun portal L-frame).
        let source_pos = BlockPos::new(8, 64, 8);
        world.set_block_state(
            &source_pos.north(),
            Block::DIRT.default_state.id,
            BlockFlags::NOTIFY_LISTENERS,
        );
        world.set_block_state(
            &source_pos.east(),
            Block::DIRT.default_state.id,
            BlockFlags::NOTIFY_LISTENERS,
        );
        world.set_block_state(
            &source_pos,
            Block::WATER.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );

        // Tick 25 times (water delay is 5 ticks: t=5 drops to y=63, t=10 spreads sideways at y=64 & drops to y=62).
        for _ in 0..25 {
            server.tick();
        }

        // Source block should have flowed straight down...
        assert_eq!(world.get_block(&BlockPos::new(8, 63, 8)), &Block::WATER);
        assert_eq!(world.get_block(&BlockPos::new(8, 62, 8)), &Block::WATER);
        assert_eq!(world.get_block(&BlockPos::new(8, 61, 8)), &Block::WATER);

        // ...AND flowed outward at y=64 to its open sides (West and South)!
        assert_eq!(world.get_block(&source_pos.west()), &Block::WATER);
        assert_eq!(world.get_block(&source_pos.south()), &Block::WATER);
        let west_props = FlowingFluidProperties::from_state_id(
            world.get_block_state_id(&source_pos.west()),
            &Fluid::WATER,
        );
        assert!(matches!(
            west_props,
            Some(FlowingFluidProperties {
                level: Level::L7,
                falling: Falling::False
            })
        ));

        // Meanwhile, a falling water block with open space below (e.g. (7, 63, 8) above (7, 62, 8))
        // must NOT spread further sideways mid-air to (6, 63, 8).
        assert_eq!(world.get_block(&BlockPos::new(7, 63, 8)), &Block::WATER);
        assert_eq!(world.get_block(&BlockPos::new(6, 63, 8)), &Block::AIR);

        server.shutdown().await;
    }

    #[tokio::test]
    async fn source_above_water_source_spreads_but_falling_water_above_source_does_not() {
        let server = TestServer::new();
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        load_active_chunk(&world);

        // 5x5 flat water pool at y = 61 above stone at y = 60.
        for x in 4..=12 {
            for z in 4..=12 {
                world.set_block_state(
                    &BlockPos::new(x, 60, z),
                    Block::STONE.default_state.id,
                    BlockFlags::NOTIFY_LISTENERS,
                );
                world.set_block_state(
                    &BlockPos::new(x, 61, z),
                    Block::WATER.default_state.id,
                    BlockFlags::NOTIFY_LISTENERS,
                );
            }
        }

        // Case 1: water source directly on top of the pool at (6, 62, 8) must spread sideways.
        let on_pool = BlockPos::new(6, 62, 8);
        world.set_block_state(
            &on_pool,
            Block::WATER.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );

        // Case 2: falling water at (10, 62, 8) fed by a walled source at (10, 63, 8) must NOT spread at y = 62.
        let high_source = BlockPos::new(10, 63, 8);
        for dir in BlockDirection::horizontal() {
            world.set_block_state(
                &high_source.offset(dir.to_offset()),
                Block::STONE.default_state.id,
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
        world.set_block_state(
            &high_source,
            Block::WATER.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );

        for _ in 0..20 {
            server.tick();
        }

        assert_eq!(world.get_block(&on_pool.west()), &Block::WATER);
        assert_eq!(world.get_block(&BlockPos::new(10, 62, 8)), &Block::WATER);
        assert_eq!(world.get_block(&BlockPos::new(11, 62, 8)), &Block::AIR);

        server.shutdown().await;
    }

    #[tokio::test]
    async fn lava_falling_onto_water_forms_stone() {
        let server = TestServer::new();
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        load_active_chunk(&world);

        world.set_block_state(
            &BlockPos::new(8, 60, 8),
            Block::STONE.default_state.id,
            BlockFlags::NOTIFY_LISTENERS,
        );
        world.set_block_state(
            &BlockPos::new(8, 61, 8),
            Block::WATER.default_state.id,
            BlockFlags::NOTIFY_LISTENERS,
        );
        world.set_block_state(
            &BlockPos::new(8, 62, 8),
            Block::LAVA.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );

        // Overworld lava tick delay is 30 ticks.
        for _ in 0..35 {
            server.tick();
        }

        assert_eq!(world.get_block(&BlockPos::new(8, 61, 8)), &Block::STONE);
        server.shutdown().await;
    }
}
