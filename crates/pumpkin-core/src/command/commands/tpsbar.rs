use pumpkin_util::PermissionLvl;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;
use pumpkin_util::text::color::NamedColor;

use crate::command::argument_builder::{ArgumentBuilder, command};
use crate::command::context::command_context::CommandContext;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};

const DESCRIPTION: &str = "Toggles a live performance bossbar.";
const PERMISSION: &str = "beetroot:command.tpsbar";

struct TpsBarExecutor;

impl CommandExecutor for TpsBarExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let server = context.server();
        let player = context.source.player_or_err()?;
        let enabled = server.tps_bar.toggle(player, server);
        let msg = if enabled {
            TextComponent::text("TPS bar enabled.").color_named(NamedColor::Green)
        } else {
            TextComponent::text("TPS bar disabled.").color_named(NamedColor::Gray)
        };
        context.source.send_message(msg);
        Ok(i32::from(enabled))
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    let cmd = command("tpsbar", DESCRIPTION)
        .requires(PERMISSION)
        .executes(TpsBarExecutor);
    dispatcher.register_with_aliases(cmd, &["tpsb"]);
}
