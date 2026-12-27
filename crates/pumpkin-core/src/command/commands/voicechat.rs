use pumpkin_util::PermissionLvl;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::{TextComponent, color::NamedColor};

use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::core::string::StringArgumentType;
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::REQUIRES_PLAYER;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::voice::protocol::GroupType;

const DESCRIPTION: &str = "Manages proximity voice chat.";
const PERMISSION: &str = "pumpkin:command.voicechat";
const ADMIN_PERMISSION: &str = "voicechat.admin";

const ARG_PLAYER: &str = "player";
const ARG_GROUP: &str = "group";
const ARG_PASSWORD: &str = "password";

const fn group_type_label(group_type: GroupType) -> &'static str {
    match group_type {
        GroupType::Normal => "normal",
        GroupType::Open => "open",
        GroupType::Isolated => "isolated",
    }
}

struct HelpExecutor;

impl CommandExecutor for HelpExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(server) = context.source.server.as_ref() else {
            return Ok(0);
        };
        let voice = &server.voice_server;

        context.source.send_message(
            TextComponent::text("=== Voice Chat ===").color_named(NamedColor::Gold),
        );

        if let Some(player) = context.source.as_player() {
            let uuid = player.gameprofile.id;
            let connected = voice.is_player_connected(uuid);
            let status_text = if !voice.is_running() {
                TextComponent::text("Status: Server voice chat is disabled")
                    .color_named(NamedColor::Gray)
            } else if connected {
                TextComponent::text("Status: Connected").color_named(NamedColor::Green)
            } else {
                TextComponent::text("Status: Not connected").color_named(NamedColor::Red)
            };
            context.source.send_message(status_text);

            let group_line = match voice.player_group(uuid) {
                Some(group) => {
                    let lock = if group.has_password {
                        ", password-protected"
                    } else {
                        ""
                    };
                    TextComponent::text(format!(
                        "Group: {} ({}{lock})",
                        group.name,
                        group_type_label(group.group_type)
                    ))
                    .color_named(NamedColor::Aqua)
                }
                None => TextComponent::text("Group: None").color_named(NamedColor::Gray),
            };
            context.source.send_message(group_line);
        } else {
            let state = if voice.is_running() {
                TextComponent::text("Voice chat server: Running").color_named(NamedColor::Green)
            } else {
                TextComponent::text("Voice chat server: Stopped").color_named(NamedColor::Red)
            };
            context.source.send_message(state);
        }

        context.source.send_message(
            TextComponent::text("/voicechat help - Show this help and status")
                .color_named(NamedColor::Yellow),
        );
        context.source.send_message(
            TextComponent::text("/voicechat join <group> [password] - Join a voice group")
                .color_named(NamedColor::Yellow),
        );
        context.source.send_message(
            TextComponent::text("/voicechat leave - Leave your current voice group")
                .color_named(NamedColor::Yellow),
        );
        context.source.send_message(
            TextComponent::text("/voicechat invite <player> - Invite a player to your group")
                .color_named(NamedColor::Yellow),
        );
        if context.source.has_permission(ADMIN_PERMISSION) {
            context.source.send_message(
                TextComponent::text("/voicechat test <player> - Send a voice ping test")
                    .color_named(NamedColor::Yellow),
            );
        }

        Ok(1)
    }
}

struct TestExecutor;

impl CommandExecutor for TestExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(server) = context.source.server.as_ref() else {
            return Ok(0);
        };
        let requester = context
            .source
            .as_player()
            .ok_or_else(|| REQUIRES_PLAYER.create_without_context())?;
        let target = EntityArgumentType::get_player(context, ARG_PLAYER)?;

        match server
            .voice_server
            .send_ping_test(&requester, &target, server)
        {
            Ok(()) => {
                context.source.send_message(
                    TextComponent::text(format!(
                        "Sent voice chat ping test to {}.",
                        target.gameprofile.name
                    ))
                    .color_named(NamedColor::Green),
                );
                Ok(1)
            }
            Err(err) => {
                context
                    .source
                    .send_message(TextComponent::text(err).color_named(NamedColor::Red));
                Ok(0)
            }
        }
    }
}

struct InviteExecutor;

impl CommandExecutor for InviteExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(server) = context.source.server.as_ref() else {
            return Ok(0);
        };
        let inviter = context
            .source
            .as_player()
            .ok_or_else(|| REQUIRES_PLAYER.create_without_context())?;
        let target = EntityArgumentType::get_player(context, ARG_PLAYER)?;

        match server.voice_server.invite_player(&inviter, &target) {
            Ok(msg) => {
                context
                    .source
                    .send_message(TextComponent::text(msg).color_named(NamedColor::Green));
                Ok(1)
            }
            Err(err) => {
                context
                    .source
                    .send_message(TextComponent::text(err).color_named(NamedColor::Red));
                Ok(0)
            }
        }
    }
}

struct JoinExecutor {
    with_password: bool,
}

impl CommandExecutor for JoinExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(server) = context.source.server.as_ref() else {
            return Ok(0);
        };
        let player = context
            .source
            .as_player()
            .ok_or_else(|| REQUIRES_PLAYER.create_without_context())?;
        let query = StringArgumentType::get(context, ARG_GROUP)?;
        let password = if self.with_password {
            Some(StringArgumentType::get(context, ARG_PASSWORD)?)
        } else {
            None
        };

        let Some(group) = server.voice_server.find_group_by_name_or_id(query) else {
            context.source.send_message(
                TextComponent::text(format!("Voice chat group '{query}' not found."))
                    .color_named(NamedColor::Red),
            );
            return Ok(0);
        };

        match server
            .voice_server
            .join_group_by_id(&player, server, group.id, password)
        {
            Ok(msg) => {
                context
                    .source
                    .send_message(TextComponent::text(msg).color_named(NamedColor::Green));
                Ok(1)
            }
            Err(err) => {
                context
                    .source
                    .send_message(TextComponent::text(err).color_named(NamedColor::Red));
                Ok(0)
            }
        }
    }
}

struct LeaveExecutor;

impl CommandExecutor for LeaveExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(server) = context.source.server.as_ref() else {
            return Ok(0);
        };
        let player = context
            .source
            .as_player()
            .ok_or_else(|| REQUIRES_PLAYER.create_without_context())?;

        match server.voice_server.leave_group(&player, server) {
            Ok(msg) => {
                context
                    .source
                    .send_message(TextComponent::text(msg).color_named(NamedColor::Green));
                Ok(1)
            }
            Err(err) => {
                context
                    .source
                    .send_message(TextComponent::text(err).color_named(NamedColor::Red));
                Ok(0)
            }
        }
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry
        .register_permission(Permission::new(
            PERMISSION,
            DESCRIPTION,
            PermissionDefault::Allow,
        ))
        .unwrap_or_else(|e| tracing::warn!("{e}"));

    registry
        .register_permission(Permission::new(
            ADMIN_PERMISSION,
            "Allows running voice chat diagnostic commands.",
            PermissionDefault::Op(PermissionLvl::Two),
        ))
        .unwrap_or_else(|e| tracing::warn!("{e}"));

    let cmd = command("voicechat", DESCRIPTION)
        .requires(PERMISSION)
        .executes(HelpExecutor)
        .then(literal("help").executes(HelpExecutor))
        .then(
            literal("test")
                .requires(ADMIN_PERMISSION)
                .then(argument(ARG_PLAYER, EntityArgumentType::Player).executes(TestExecutor)),
        )
        .then(
            literal("invite")
                .then(argument(ARG_PLAYER, EntityArgumentType::Player).executes(InviteExecutor)),
        )
        .then(
            literal("join").then(
                argument(ARG_GROUP, StringArgumentType::QuotablePhrase)
                    .executes(JoinExecutor {
                        with_password: false,
                    })
                    .then(
                        argument(ARG_PASSWORD, StringArgumentType::GreedyPhrase).executes(
                            JoinExecutor {
                                with_password: true,
                            },
                        ),
                    ),
            ),
        )
        .then(literal("leave").executes(LeaveExecutor));

    dispatcher.register_with_aliases(cmd, &["vc"]);
}
