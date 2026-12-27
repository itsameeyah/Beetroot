use std::sync::Arc;

use pumpkin_data::attributes::Attributes;

use super::super::BrainTick;
use super::super::memory::{MemoryModuleId, types};
use super::{Sensor, is_entity_attackable, is_entity_targetable};
use crate::entity::player::Player;

const REQUIRES: [MemoryModuleId; 4] = [
    types::NEAREST_PLAYERS.id(),
    types::NEAREST_VISIBLE_PLAYER.id(),
    types::NEAREST_VISIBLE_ATTACKABLE_PLAYER.id(),
    types::NEAREST_VISIBLE_ATTACKABLE_PLAYERS.id(),
];

pub struct PlayerSensor;

impl Sensor for PlayerSensor {
    fn requires(&self) -> &'static [MemoryModuleId] {
        &REQUIRES
    }

    fn do_tick(&mut self, tick: &mut BrainTick<'_>) {
        let living = &tick.mob.get_mob_entity().living_entity;
        let position = living.entity.pos.load();
        let follow_range = living.get_attribute_value(&Attributes::FOLLOW_RANGE);
        let follow_range_sq = follow_range * follow_range;
        let mut players_with_dist: Vec<(f64, Arc<Player>)> = Vec::new();
        tick.world
            .for_each_player_in_radius(position, follow_range, |player, dist_sq| {
                if !player.is_spectator() && dist_sq < follow_range_sq {
                    players_with_dist.push((dist_sq, player.clone()));
                }
            });
        players_with_dist.sort_by(|a, b| a.0.total_cmp(&b.0));
        let players: Vec<Arc<Player>> = players_with_dist
            .into_iter()
            .map(|(_, player)| player)
            .collect();
        tick.state.set(types::NEAREST_PLAYERS, players.clone());

        let ctx = tick.visibility();
        let visible: Vec<Arc<Player>> = players
            .into_iter()
            .filter(|player| is_entity_targetable(&ctx, player.as_ref()))
            .collect();
        let attackable: Vec<Arc<Player>> = visible
            .iter()
            .filter(|player| is_entity_attackable(&ctx, player.as_ref()))
            .cloned()
            .collect();
        tick.state
            .set_optional(types::NEAREST_VISIBLE_PLAYER, visible.first().cloned());
        tick.state.set_optional(
            types::NEAREST_VISIBLE_ATTACKABLE_PLAYER,
            attackable.first().cloned(),
        );
        tick.state
            .set(types::NEAREST_VISIBLE_ATTACKABLE_PLAYERS, attackable);
    }
}
