use std::sync::Arc;

use pumpkin_data::entity::EntityType;
use pumpkin_util::math::boundingbox::BoundingBox;
use rand::RngExt;

use crate::entity::{EntityBase, player::Player};

use crate::world::World;

/// Player box, joined with a live vehicle's box; `true` when mounted.
pub(in crate::world) fn pickup_body(player: &Player) -> (BoundingBox, bool) {
    let entity = player.get_entity();
    let hitbox = entity.bounding_box.load();
    match entity.get_vehicle() {
        Some(vehicle) if !vehicle.get_entity().is_removed() => (
            hitbox.minmax(&vehicle.get_entity().bounding_box.load()),
            true,
        ),
        _ => (hitbox, false),
    }
}

pub fn pickup_area(player: &Player) -> BoundingBox {
    let (body, mounted) = pickup_body(player);
    if mounted {
        body.expand(1.0, 0.0, 1.0)
    } else {
        body.expand(1.0, 0.5, 1.0)
    }
}

/// Vanilla `Player.aiStep` pickup: touches every entity in the area, then one random orb.
/// Runs after the player moved and before entities tick, like `doTick` after the level tick.
pub(in crate::world) fn touch_entities(world: &World, player: &Arc<Player>) {
    if player.living_entity.health.load() <= 0.0
        || player.is_spectator()
        || player.world().uuid != world.uuid
    {
        return;
    }
    let area = pickup_area(player);
    let mut touchables: Vec<Arc<dyn EntityBase>> = Vec::new();
    let mut chosen_orb: Option<Arc<dyn EntityBase>> = None;
    let mut orb_count = 0usize;
    let mut orb_rng = rand::rng();
    // Removed entities may still be indexed; vanilla's section lookup no longer has them.
    // Visit via the zero-alloc entity index API and only clone Arcs for matching touchables.
    let entities = world.entities.load();
    world
        .entity_index
        .visit_entities_in_box(&entities, &area, |entity| {
            let base = entity.get_entity();
            crate::world::entity_islands::check_reached(base.entity_id);
            if !entity.receives_player_touch() || base.is_removed() {
                return;
            }
            if base.entity_type == &EntityType::EXPERIENCE_ORB {
                orb_count += 1;
                if orb_rng.random_range(0..orb_count) == 0 {
                    chosen_orb = Some(Arc::clone(entity));
                }
            } else {
                touchables.push(Arc::clone(entity));
            }
        });
    drop(entities);

    for entity in touchables {
        if !pickup_area(player).intersects(&entity.get_entity().bounding_box.load()) {
            continue;
        }
        entity.on_player_collision(player);
        if player.world().uuid != world.uuid {
            return;
        }
    }
    if let Some(orb) = chosen_orb
        && pickup_area(player).intersects(&orb.get_entity().bounding_box.load())
    {
        orb.on_player_collision(player);
    }
}
