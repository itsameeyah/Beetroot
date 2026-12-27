use pumpkin_util::PermissionLvl;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::{TextComponent, color::NamedColor};

use crate::command::argument_builder::{ArgumentBuilder, command, literal};
use crate::command::context::command_context::CommandContext;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};

const DESCRIPTION: &str = "Manages Beetroot performance configuration.";
const PERMISSION: &str = "pumpkin:command.beetroot";

struct ReloadExecutor;

impl CommandExecutor for ReloadExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        match pumpkin_config::beetroot::reload() {
            Ok(_cfg) => {
                if let Some(server) = context.source.server.as_ref() {
                    server.voice_server.on_config_reload(server);
                }
                let path = pumpkin_config::beetroot::config_path();
                context.source.send_message(
                    TextComponent::text(format!(
                        "Reloaded beetroot configuration from {}.",
                        path.display()
                    ))
                    .color_named(NamedColor::Green),
                );
                Ok(1)
            }
            Err(err) => {
                context.source.send_message(
                    TextComponent::text(format!("Failed to reload beetroot.yml: {err}"))
                        .color_named(NamedColor::Red),
                );
                Ok(0)
            }
        }
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Three),
    ));

    dispatcher.register(
        command("beetroot", DESCRIPTION)
            .requires(PERMISSION)
            .then(literal("reload").executes(ReloadExecutor)),
    );
}
