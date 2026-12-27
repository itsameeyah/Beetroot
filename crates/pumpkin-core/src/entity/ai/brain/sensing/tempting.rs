use std::sync::Arc;

use pumpkin_data::attributes::Attributes;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::{self, Taggable};

use super::super::BrainTick;
use super::super::memory::{MemoryModuleId, types};
use super::Sensor;
use crate::entity::ai::target_predicate::TargetPredicate;
use crate::entity::mob::Mob;
use crate::entity::player::Player;

const REQUIRES: [MemoryModuleId; 1] = [types::TEMPTING_PLAYER.id()];

/// The nearest player holding an item the mob is tempted by.
pub struct TemptingSensor {
    temptations: fn(&dyn Mob, &ItemStack) -> bool,
}

impl TemptingSensor {
    #[must_use]
    pub const fn for_animal() -> Self {
        Self {
            temptations: |mob, stack| mob.as_animal().is_some_and(|animal| animal.is_food(stack)),
        }
    }

    #[must_use]
    pub const fn for_frog() -> Self {
        Self {
            temptations: |_, stack| stack.item.has_tag(&tag::Item::MINECRAFT_FROG_FOOD),
        }
    }

    #[must_use]
    pub const fn for_nautilus() -> Self {
        Self {
            temptations: |_, stack| stack.item.has_tag(&tag::Item::MINECRAFT_NAUTILUS_FOOD),
        }
    }
}

impl Sensor for TemptingSensor {
    fn requires(&self) -> &'static [MemoryModuleId] {
        &REQUIRES
    }

    fn do_tick(&mut self, tick: &mut BrainTick<'_>) {
        let mob = tick.mob;
        let living = &mob.get_mob_entity().living_entity;
        let tempt_range = living.get_attribute_value(&Attributes::TEMPT_RANGE);
        let targeting = TargetPredicate::create_non_attackable()
            .ignore_visibility()
            .set_base_max_distance(tempt_range);
        let search_radius = (tempt_range
            * f64::from(pumpkin_data::data_component_impl::MobVisibilityImpl::MAX_VISIBILITY))
        .max(2.0);
        let position = living.entity.pos.load();
        let mut best: Option<(f64, Arc<Player>)> = None;
        tick.world
            .for_each_player_in_radius(position, search_radius, |player, dist_sq| {
                if best
                    .as_ref()
                    .is_some_and(|(best_dist_sq, _)| dist_sq >= *best_dist_sq)
                {
                    return;
                }
                if player.is_spectator() {
                    return;
                }
                let inventory = player.inventory();
                if ((self.temptations)(mob, &inventory.held_item())
                    || (self.temptations)(mob, &inventory.off_hand_item()))
                    && !mob.has_passenger(player.as_ref())
                    && targeting.test(tick.world, Some(mob), player.as_ref())
                {
                    best = Some((dist_sq, player.clone()));
                }
            });
        tick.state
            .set_optional(types::TEMPTING_PLAYER, best.map(|(_, player)| player));
    }
}
