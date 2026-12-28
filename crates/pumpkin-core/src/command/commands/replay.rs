//! `/replay` (alias `/flashback`) command for live control of Flashback server-side recording.

use std::path::PathBuf;

use pumpkin_util::PermissionLvl;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::{TextComponent, color::NamedColor};

use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::core::string::StringArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::replay::format::{MarkerPosition, short_dimension_name};
use crate::replay::snapshot::vec3_to_marker_pos;
use crate::replay::verifier::verify_flashback_zip;

const DESCRIPTION: &str = "Manages built-in Flashback server-side replay recording.";
const PERMISSION: &str = "pumpkin:command.replay";

const ARG_NAME: &str = "name";
const ARG_DESCRIPTION: &str = "description";
const ARG_FILE: &str = "file";

struct HelpExecutor;

impl CommandExecutor for HelpExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        context.source.send_message(
            TextComponent::text("=== Beetroot Flashback Replay ===").color_named(NamedColor::Gold),
        );
        for line in [
            "/replay start [name] - Start whole-world Flashback recording",
            "/replay stop - Stop and save active recording(s) to .zip",
            "/replay pause - Pause active recording",
            "/replay resume - Resume paused recording",
            "/replay marker <description> - Add a timeline marker at the current tick",
            "/replay status - Show live recording stats per dimension",
            "/replay verify <file> - Validate a saved Flashback .zip file",
            "/replay reload - Reload flashback.yml",
        ] {
            context
                .source
                .send_message(TextComponent::text(line).color_named(NamedColor::Yellow));
        }
        Ok(1)
    }
}

struct StartExecutor {
    has_name: bool,
}

impl CommandExecutor for StartExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(server) = context.source.server.as_ref() else {
            return Ok(0);
        };
        let custom_name = if self.has_name {
            StringArgumentType::get(context, ARG_NAME).ok()
        } else {
            None
        };

        match server.replay_manager.start(server, custom_name) {
            Ok(session_name) => {
                context.source.send_message(
                    TextComponent::text(format!(
                        "Started Flashback whole-world recording '{session_name}'."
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

struct StopExecutor;

impl CommandExecutor for StopExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(server) = context.source.server.as_ref() else {
            return Ok(0);
        };
        match server.replay_manager.stop() {
            Ok(session_name) => {
                let out_dir = pumpkin_config::flashback::get().output_directory.clone();
                context.source.send_message(
                    TextComponent::text(format!(
                        "Stopped recording '{session_name}'. Finalizing .zip archive(s) in '{out_dir}/' in the background..."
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

struct PauseExecutor;

impl CommandExecutor for PauseExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(server) = context.source.server.as_ref() else {
            return Ok(0);
        };
        match server.replay_manager.pause() {
            Ok(()) => {
                context.source.send_message(
                    TextComponent::text("Paused Flashback recording.")
                        .color_named(NamedColor::Yellow),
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

struct ResumeExecutor;

impl CommandExecutor for ResumeExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(server) = context.source.server.as_ref() else {
            return Ok(0);
        };
        match server.replay_manager.resume() {
            Ok(()) => {
                context.source.send_message(
                    TextComponent::text("Resumed Flashback recording.")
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

struct MarkerExecutor;

impl CommandExecutor for MarkerExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(server) = context.source.server.as_ref() else {
            return Ok(0);
        };
        let description = StringArgumentType::get(context, ARG_DESCRIPTION)?.to_string();
        let position = context.source.as_player().map(|player| MarkerPosition {
            position: vec3_to_marker_pos(player.position()),
            dimension: player.world().dimension.minecraft_name.to_string(),
        });

        match server
            .replay_manager
            .add_marker(description.clone(), position)
        {
            Ok(tick) => {
                let secs = tick / 20;
                context.source.send_message(
                    TextComponent::text(format!(
                        "Added marker '{description}' at {:02}:{:02} (tick {tick}).",
                        secs / 60,
                        secs % 60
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

struct StatusExecutor;

impl CommandExecutor for StatusExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(server) = context.source.server.as_ref() else {
            return Ok(0);
        };
        let Some(status) = server.replay_manager.status() else {
            let cfg = pumpkin_config::flashback::get();
            let state = if cfg.enabled { "Idle" } else { "Disabled" };
            context.source.send_message(
                TextComponent::text(format!(
                    "Flashback replay: {state} (output: '{}/')",
                    cfg.output_directory
                ))
                .color_named(NamedColor::Gray),
            );
            return Ok(1);
        };

        let secs = status.session_ticks / 20;
        let state_label = if status.paused { "PAUSED" } else { "RECORDING" };
        let mb = status.raw_bytes_written as f64 / (1024.0 * 1024.0);
        context.source.send_message(
            TextComponent::text(format!(
                "=== Flashback [{state_label}] '{}' ===",
                status.session_name
            ))
            .color_named(NamedColor::Gold),
        );
        context.source.send_message(
            TextComponent::text(format!(
                "Duration: {:02}:{:02} ({} ticks) | Raw written: {mb:.2} MiB | Cached chunks: {} | Queue: {} | Dropped: {}",
                secs / 60,
                secs % 60,
                status.session_ticks,
                status.cached_chunks,
                status.queued_events,
                status.dropped_events
            ))
            .color_named(NamedColor::Aqua),
        );

        if status.dimensions.is_empty() {
            context.source.send_message(
                TextComponent::text("Active dimensions: none yet (waiting for first player)")
                    .color_named(NamedColor::Gray),
            );
        } else {
            for (dim_id, ticks, chunks, bytes) in status.dimensions {
                let dim_mb = bytes as f64 / (1024.0 * 1024.0);
                context.source.send_message(
                    TextComponent::text(format!(
                        "  - {}: {} ticks | {} cached chunks | {dim_mb:.2} MiB",
                        short_dimension_name(&dim_id),
                        ticks,
                        chunks
                    ))
                    .color_named(NamedColor::White),
                );
            }
        }
        Ok(1)
    }
}

struct VerifyExecutor;

impl CommandExecutor for VerifyExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let file_arg = StringArgumentType::get(context, ARG_FILE)?;
        let cfg = pumpkin_config::flashback::get();
        let candidate = PathBuf::from(file_arg);
        let path = if candidate.is_absolute() || candidate.exists() {
            candidate
        } else {
            let mut p = PathBuf::from(&cfg.output_directory).join(file_arg);
            if !p.exists() && p.extension().is_none() {
                p.set_extension("zip");
            }
            p
        };

        let report = verify_flashback_zip(&path);
        if report.valid {
            let secs = report.total_ticks / 20;
            let mb = report.zip_size_bytes as f64 / (1024.0 * 1024.0);
            context.source.send_message(
                TextComponent::text(format!(
                    "VALID Flashback archive '{}': {} ({:02}:{:02}, {} ticks, {} chunk file(s), {} cached chunks, {} voice frames, {} actions, {} markers, {mb:.2} MiB, protocol {})",
                    path.display(),
                    report.name,
                    secs / 60,
                    secs % 60,
                    report.total_ticks,
                    report.chunk_files,
                    report.cached_chunks,
                    report.voice_frames,
                    report.total_actions,
                    report.markers,
                    report.protocol_version
                ))
                .color_named(NamedColor::Green),
            );
            Ok(1)
        } else {
            context.source.send_message(
                TextComponent::text(format!(
                    "INVALID Flashback archive '{}' ({} error(s)):",
                    path.display(),
                    report.errors.len()
                ))
                .color_named(NamedColor::Red),
            );
            for err in report.errors.iter().take(10) {
                context.source.send_message(
                    TextComponent::text(format!("  - {err}")).color_named(NamedColor::Red),
                );
            }
            Ok(0)
        }
    }
}

struct ReloadExecutor;

impl CommandExecutor for ReloadExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        match pumpkin_config::flashback::reload() {
            Ok(_) => {
                let path = pumpkin_config::flashback::config_path();
                context.source.send_message(
                    TextComponent::text(format!("Reloaded flashback.yml from {}.", path.display()))
                        .color_named(NamedColor::Green),
                );
                Ok(1)
            }
            Err(err) => {
                context.source.send_message(
                    TextComponent::text(format!("Failed to reload flashback.yml: {err}"))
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
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    let cmd = command("replay", DESCRIPTION)
        .requires(PERMISSION)
        .executes(HelpExecutor)
        .then(
            literal("start")
                .executes(StartExecutor { has_name: false })
                .then(
                    argument(ARG_NAME, StringArgumentType::SingleWord)
                        .executes(StartExecutor { has_name: true }),
                ),
        )
        .then(literal("stop").executes(StopExecutor))
        .then(literal("pause").executes(PauseExecutor))
        .then(literal("resume").executes(ResumeExecutor))
        .then(literal("marker").then(
            argument(ARG_DESCRIPTION, StringArgumentType::GreedyPhrase).executes(MarkerExecutor),
        ))
        .then(literal("status").executes(StatusExecutor))
        .then(
            literal("verify")
                .then(argument(ARG_FILE, StringArgumentType::SingleWord).executes(VerifyExecutor)),
        )
        .then(literal("reload").executes(ReloadExecutor));

    dispatcher.register_with_aliases(cmd, &["flashback"]);
}
