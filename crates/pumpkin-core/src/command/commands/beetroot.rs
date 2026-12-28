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
        let beetroot_res = pumpkin_config::beetroot::reload();
        let voicechat_res = pumpkin_config::voicechat::reload();
        let flashback_res = pumpkin_config::flashback::reload();

        if voicechat_res.is_ok()
            && let Some(server) = context.source.server.as_ref()
        {
            server.voice_server.on_config_reload(server);
        }

        let mut errors = Vec::new();
        if let Err(err) = beetroot_res {
            errors.push(format!("beetroot.yml: {err}"));
        }
        if let Err(err) = voicechat_res {
            errors.push(format!("voicechat.yml: {err}"));
        }
        if let Err(err) = flashback_res {
            errors.push(format!("flashback.yml: {err}"));
        }

        if errors.is_empty() {
            context.source.send_message(
                TextComponent::text(format!(
                    "Reloaded beetroot configuration ({}, {}, {}).",
                    pumpkin_config::beetroot::config_path().display(),
                    pumpkin_config::voicechat::config_path().display(),
                    pumpkin_config::flashback::config_path().display(),
                ))
                .color_named(NamedColor::Green),
            );
            Ok(1)
        } else {
            context.source.send_message(
                TextComponent::text(format!("Failed to reload: {}", errors.join("; ")))
                    .color_named(NamedColor::Red),
            );
            Ok(0)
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
