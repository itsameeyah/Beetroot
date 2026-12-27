use std::sync::atomic::Ordering;

use pumpkin_data::translation;
use pumpkin_util::PermissionLvl;
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use pumpkin_util::text::TextComponent;
use pumpkin_util::text::color::NamedColor;

use crate::command::CommandSender;
use crate::command::argument_builder::{ArgumentBuilder, command, literal};
use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::CommandSource;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::server::metrics::{
    format_mbps, format_ram, format_rate, process_rss_bytes, text_color_for_mspt,
};
use crate::server::perf_profiler::{
    PERF_PROFILE_DURATION, PerfProfileResult, StartPerfError, StopPerfError,
};

const DESCRIPTION: &str = "Captures info and metrics about the game for 10 seconds.";
const PERMISSION: &str = "minecraft:command.perf";

// Bedrock has no `/perf` command, so both editions use the Java keys.
const ALREADY_RUNNING_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_PERF_ALREADYRUNNING,
    translation::java::COMMANDS_PERF_ALREADYRUNNING,
);

const NOT_RUNNING_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_PERF_NOTRUNNING,
    translation::java::COMMANDS_PERF_NOTRUNNING,
);

fn send_stopped_feedback(source: &CommandSource, result: PerfProfileResult) {
    let seconds = result.duration.as_secs_f64();
    let tps = result.ticks_per_second();
    let feedback = if matches!(source.output, CommandSender::Player(_)) {
        TextComponent::translate_cross(
            translation::java::COMMANDS_PERF_STOPPED,
            translation::java::COMMANDS_PERF_STOPPED,
            [
                TextComponent::text(format!("{seconds:.2}")),
                TextComponent::text(result.ticks.to_string()),
                TextComponent::text(format!("{tps:.2}")),
            ],
        )
    } else {
        // Non-player command sources cannot resolve translation placeholders
        // server-side, so they receive an already-rendered message.
        TextComponent::text(format!(
            "Stopped performance profiling after {seconds:.2} seconds and {} ticks ({tps:.2} ticks per second)",
            result.ticks
        ))
    };
    source.send_feedback(feedback, false);
}

struct PerfStatsExecutor;

impl CommandExecutor for PerfStatsExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let server = context.server();
        let max_tps = server.basic_config.tps as f64;
        let mspt = server.get_mspt();
        let tps = server.get_tps().min(max_tps);
        let tick_pct = if max_tps > 0.0 {
            mspt * max_tps / 10.0
        } else {
            0.0
        };
        let color = text_color_for_mspt(mspt);

        let rss = process_rss_bytes();
        let (tx_bps, rx_bps) = server.bandwidth.rates();
        let online = server.get_player_count();
        let max_players = server.max_players();

        let worlds = server.worlds.load();
        let mut loaded_chunks: usize = 0;
        let mut active_chunks: usize = 0;
        let mut entities: usize = 0;
        let mut block_entities: usize = 0;
        for world in worlds.iter() {
            loaded_chunks = loaded_chunks.saturating_add(world.level.loaded_chunks.len());
            active_chunks = active_chunks.saturating_add(
                world
                    .active_chunks
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len(),
            );
            entities = entities.saturating_add(world.entities.load().len());
            block_entities = block_entities.saturating_add(
                world
                    .block_entities
                    .iter()
                    .map(|entry| entry.value().len())
                    .sum::<usize>(),
            );
        }

        let header = TextComponent::text("--- Beetroot Performance ---").color_named(NamedColor::Gold);
        let tps_line = TextComponent::text("TPS: ")
            .color_named(NamedColor::Gray)
            .add_child(TextComponent::text(format!("{tps:.1}")).color_named(color))
            .add_child(TextComponent::text(format!(" / {max_tps:.1} | MSPT: ")).color_named(NamedColor::Gray))
            .add_child(TextComponent::text(format!("{mspt:.2}ms ({tick_pct:.1}% tick)")).color_named(color));
        let net_line = TextComponent::text("RAM: ")
            .color_named(NamedColor::Gray)
            .add_child(TextComponent::text(format!("{} RSS", format_ram(rss))).color_named(NamedColor::Aqua))
            .add_child(TextComponent::text(" | Network: TX ").color_named(NamedColor::Gray))
            .add_child(
                TextComponent::text(format!("{} ({})", format_rate(tx_bps), format_mbps(tx_bps)))
                    .color_named(NamedColor::White),
            )
            .add_child(TextComponent::text(" | RX ").color_named(NamedColor::Gray))
            .add_child(
                TextComponent::text(format!("{} ({})", format_rate(rx_bps), format_mbps(rx_bps)))
                    .color_named(NamedColor::White),
            );
        let mut players_line = TextComponent::text("Players: ")
            .color_named(NamedColor::Gray)
            .add_child(TextComponent::text(format!("{online} / {max_players}")).color_named(NamedColor::White));
        if server.voice_server.is_running() {
            let voice_count = server.voice_server.connected_count();
            players_line = players_line
                .add_child(TextComponent::text(" | Voice: ").color_named(NamedColor::Gray))
                .add_child(
                    TextComponent::text(format!("{voice_count} connected"))
                        .color_named(NamedColor::Green),
                );
        }
        let world_line = TextComponent::text(format!(
            "Worlds: {loaded_chunks} loaded chunks ({active_chunks} active) | {entities} entities | {block_entities} block entities"
        ))
        .color_named(NamedColor::Gray);

        context.source.send_message(header);
        context.source.send_message(tps_line);
        context.source.send_message(net_line);
        context.source.send_message(players_line);
        context.source.send_message(world_line);

        Ok(tps as i32)
    }
}

struct PerfStartExecutor;

impl CommandExecutor for PerfStartExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let server = context.server();
        let current_tick = server.tick_count.load(Ordering::Relaxed);
        let generation = server.perf_profiler.start(current_tick).map_err(
            |StartPerfError::AlreadyRunning| ALREADY_RUNNING_ERROR_TYPE.create_without_context(),
        )?;

        context.source.send_feedback(
            TextComponent::translate_cross(
                translation::java::COMMANDS_PERF_STARTED,
                translation::java::COMMANDS_PERF_STARTED,
                [],
            ),
            false,
        );

        // The command can run on the tick thread, outside a Tokio runtime context.
        let runtime = server.runtime.clone();
        let server = server.clone();
        let source = context.source.clone();
        runtime.spawn(async move {
            tokio::time::sleep(PERF_PROFILE_DURATION).await;
            let current_tick = server.tick_count.load(Ordering::Relaxed);
            if let Some(result) = server
                .perf_profiler
                .stop_if_generation(generation, current_tick)
            {
                send_stopped_feedback(&source, result);
            }
        });

        Ok(0)
    }
}

struct PerfStopExecutor;

impl CommandExecutor for PerfStopExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let server = context.server();
        let current_tick = server.tick_count.load(Ordering::Relaxed);
        let result = server
            .perf_profiler
            .stop(current_tick)
            .map_err(|StopPerfError::NotRunning| NOT_RUNNING_ERROR_TYPE.create_without_context())?;

        send_stopped_feedback(&context.source, result);

        Ok(0)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Four),
    ));

    dispatcher.register(
        command("perf", DESCRIPTION)
            .requires(PERMISSION)
            .executes(PerfStatsExecutor)
            .then(literal("start").executes(PerfStartExecutor))
            .then(literal("stop").executes(PerfStopExecutor)),
    );
}
