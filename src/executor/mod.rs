//! Test executor module - core test orchestration

mod actions;
pub mod adapter;
mod block;
mod events;
mod handlers;
mod recorder;
mod tick;

use crate::bot::TestBot;
use adapter::MinecraftWorld;
use anyhow::Result;
use colored::Colorize;
use flint_core::loader::TestLoader;
use flint_core::results::{ActionOutcome, AssertPosition, AssertionResult, TestResult};
use flint_core::test_spec::{ActionType, AssertType, TestSpec, TimelineEntry};
use flint_core::timeline::TimelineAggregate;
use flint_core::traits::{FlintPlayer, FlintWorld};
use std::collections::BTreeSet;
use std::io::Write;

// Timing constants
const DEFAULT_TESTS_DIR: &str = "FlintBenchmark/tests";

fn cleanup_entity_types(test: &TestSpec) -> BTreeSet<String> {
    let mut entity_types: BTreeSet<_> = test
        .timeline
        .iter()
        .filter_map(|entry| match &entry.action_type {
            ActionType::Assert { checks } => Some(checks),
            _ => None,
        })
        .flatten()
        .filter_map(|check| match check {
            AssertType::Entity(check) => check.entity_type.clone(),
            _ => None,
        })
        .filter(|entity_type| {
            !entity_type.is_empty()
                && entity_type.chars().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | ':' | '.')
                })
        })
        .collect();
    // Blocks and containers can leave drops even when the timeline never asserts an item entity.
    entity_types.insert("minecraft:item".to_owned());
    entity_types
}

// Progress bar constants
const PROGRESS_BAR_WIDTH: usize = 40;

pub struct TestExecutor {
    pub bot: TestBot,
    recorder: Option<recorder::RecorderState>,
    verbose: bool,
    quiet: bool,
    fail_fast: bool,
    pos1: Option<[i32; 3]>,
    last_assert_pos: Vec<String>,
    events_path: Option<std::path::PathBuf>,
    events: Option<events::JsonlWriter>,
    enable_breakpoints: bool,
}

impl Default for TestExecutor {
    fn default() -> Self {
        Self {
            bot: TestBot::new(),
            recorder: None,
            verbose: false,
            quiet: false,
            fail_fast: false,
            pos1: None,
            last_assert_pos: vec![],
            events_path: None,
            events: None,
            enable_breakpoints: true,
        }
    }
}

impl TestExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_verbose(&mut self, verbose: bool) {
        self.verbose = verbose;
    }

    pub fn set_quiet(&mut self, quiet: bool) {
        self.quiet = quiet;
    }

    pub fn set_fail_fast(&mut self, fail_fast: bool) {
        self.fail_fast = fail_fast;
    }

    pub fn set_enable_breakpoints(&mut self, enable: bool) {
        self.enable_breakpoints = enable;
    }

    /// Enable JSONL event emission.
    pub fn set_events_path(&mut self, path: std::path::PathBuf) {
        self.events_path = Some(path);
    }

    pub fn connect(&mut self, server: &str) -> Result<()> {
        self.bot.connect(server)
    }

    /// Start a recording session before or during interactive mode.
    pub fn start_recording(
        &mut self,
        test_name: &str,
        test_loader: &TestLoader,
        player_name: Option<String>,
    ) -> Result<()> {
        self.handle_record_start(test_name, test_loader, player_name)
    }

    /// Helper to get a mutable reference to the recorder, or return an error
    fn require_recorder(&mut self) -> Option<&mut recorder::RecorderState> {
        self.recorder.as_mut()
    }

    /// Helper to apply offset to a position
    fn apply_offset(&self, pos: [i32; 3], offset: [i32; 3]) -> [i32; 3] {
        [pos[0] + offset[0], pos[1] + offset[1], pos[2] + offset[2]]
    }

    fn forceload_regions(
        &self,
        tests_with_offsets: &[(TestSpec, [i32; 3])],
        add: bool,
    ) -> Result<()> {
        for (test, offset) in tests_with_offsets {
            let region = test.cleanup_region();
            let min = self.apply_offset(region[0], *offset);
            let max = self.apply_offset(region[1], *offset);
            let verb = if add { "add" } else { "remove" };
            // /forceload accepts block coordinates and resolves the chunks itself.
            let cmd = format!(
                "forceload {verb} {} {} {} {}",
                min[0], min[2], max[0], max[2]
            );
            self.bot.send_command_synced(&cmd)?;
        }
        Ok(())
    }

    /// Interactive mode: listen for chat commands and execute them
    pub fn interactive_mode(&mut self, test_loader: &mut TestLoader) -> Result<()> {
        // Interactive mode always uses verbose output
        self.verbose = true;

        // Send help message to chat (without ! to avoid self-triggering)
        self.bot
            .send_command_synced("say FlintMC Interactive Mode active")?;
        self.bot.send_command_synced(
            "say Type: help, search, run, run-all, run-tags, list, reload, stop (prefix with !)",
        )?;

        // Drain any messages
        tick::drain_chat_messages(&mut self.bot);

        // Collect all tests upfront
        let mut all_test_files = test_loader.collect_all_test_files()?;

        loop {
            // Poll for chat messages
            if let Some((sender, message)) = self
                .bot
                .recv_chat_timeout(std::time::Duration::from_millis(tick::CHAT_POLL_TIMEOUT_MS))
            {
                let Some((command, args)) = handlers::parse_command(&message) else {
                    continue;
                };

                match command.as_str() {
                    "!help" => {
                        self.handle_help()?;
                    }

                    "!list" => {
                        self.handle_list(&all_test_files)?;
                    }

                    "!search" => {
                        if args.is_empty() {
                            self.bot.send_command("say Usage: !search <pattern>")?;
                            continue;
                        }
                        let pattern = args.join(" ");
                        self.handle_search(&all_test_files, &pattern)?;
                    }

                    "!run" => {
                        if args.is_empty() {
                            self.bot
                                .send_command("say Usage: !run <test_name> [step]")?;
                            continue;
                        }

                        // Check for step flag
                        let (test_name, step_mode) =
                            if args.last().map(|s| s.as_str()) == Some("step") && args.len() > 1 {
                                (args[..args.len() - 1].join(" "), true)
                            } else {
                                (args.join(" "), false)
                            };

                        self.handle_run(&all_test_files, &test_name, step_mode)?;
                    }

                    "!run-all" => {
                        self.handle_run_all(&all_test_files)?;
                    }

                    "!run-tags" => {
                        if args.is_empty() {
                            self.bot
                                .send_command("say Usage: !run-tags <tag1,tag2,...>")?;
                            continue;
                        }
                        let tags: Vec<String> =
                            args[0].split(',').map(|s| s.trim().to_string()).collect();
                        self.handle_run_tags(test_loader, &tags)?;
                    }

                    "!stop" => {
                        self.bot
                            .send_command("say Exiting interactive mode. Goodbye!")?;
                        return Ok(());
                    }

                    "!reload" => {
                        test_loader.verify_and_rebuild_index()?;
                        all_test_files = test_loader.collect_all_test_files()?;
                        self.bot.send_command(&format!(
                            "say Reloaded {} tests",
                            all_test_files.len()
                        ))?;
                    }

                    // Recorder commands
                    "!record" => {
                        if args.is_empty() {
                            self.bot
                                .send_command("say Usage: !record <test_name> [player_name]")?;
                            self.bot.send_command(
                                "say Example: !record my_test or !record fence/fence_connect",
                            )?;
                            continue;
                        }
                        let test_name = args[0].clone();
                        let player_name = args.get(1).cloned().or_else(|| sender.clone());
                        self.handle_record_start(&test_name, test_loader, player_name)?;
                    }
                    "!assert_changes" => {
                        self.handle_record_assert_changes()?;
                    }

                    "!use" => {
                        self.handle_record_use(&args)?;
                    }

                    "!tick" | "!next" => {
                        self.handle_record_tick()?;
                    }

                    "!pos1" | "!pos" => {
                        if (!args.is_empty() && args.len() < 3) || args.len() > 3 {
                            self.bot.send_command("say Usage: !assert <x> <y> <z>")?;
                            continue;
                        }
                        self.handle_pos1(&args);
                    }

                    "!assert" => {
                        if args.len() < 3 {
                            self.bot.send_command("say Usage: !assert <x> <y> <z>")?;
                            continue;
                        }
                        self.last_assert_pos = args.clone();
                        self.handle_record_assert(&args)?;
                    }
                    "!sprint" => {
                        if args.len() != 1 {
                            self.bot.send_command("say Usage: !sprint <ticks>")?;
                            self.bot.send_command(
                                "say: please be assert before a start state of a block/region",
                            )?;
                            continue;
                        }
                        let ticks = args[0].parse::<u32>().unwrap_or(1);
                        if ticks == 0 {
                            self.bot
                                .send_command("say Sprint ticks must be greater than 0")?;
                            continue;
                        }
                        if self.last_assert_pos.is_empty() {
                            self.bot.send_command("say Please assert a position first, which should be used for each string (can be also a 3d area)")?;
                            continue;
                        }
                        self.handle_record_sprint(ticks)?;
                    }

                    "!save" => {
                        if self.handle_record_save()? {
                            // Reload tests after successful save
                            test_loader.verify_and_rebuild_index()?;
                            all_test_files = test_loader.collect_all_test_files()?;
                        }
                    }

                    "!cancel" => {
                        self.handle_record_cancel()?;
                    }

                    _ => {
                        if command.starts_with('!') {
                            self.bot.send_command(&format!(
                                "say Unknown command: {}. Type !help for commands.",
                                command
                            ))?;
                        }
                    }
                }
            }
        }
    }

    /// Scan blocks in a cube around a center point (ignores air)
    fn scan_blocks_around(
        &self,
        center: [i32; 3],
        radius: i32,
    ) -> Result<std::collections::HashMap<[i32; 3], String>> {
        self.scan_region(
            [center[0] - radius, center[1] - radius, center[2] - radius],
            [center[0] + radius, center[1] + radius, center[2] + radius],
        )
    }

    /// Scan blocks within an AABB (inclusive bounds, in world coordinates).
    fn scan_region(
        &self,
        min: [i32; 3],
        max: [i32; 3],
    ) -> Result<std::collections::HashMap<[i32; 3], String>> {
        let mut blocks = std::collections::HashMap::new();
        for x in min[0]..=max[0] {
            for y in min[1].max(-64)..=max[1].min(319) {
                for z in min[2]..=max[2] {
                    let pos = [x, y, z];
                    if let Ok(Some(block)) = self.bot.get_block(pos)
                        && !matches!(
                            block.as_str(),
                            "minecraft:air" | "minecraft:cave_air" | "minecraft:void_air"
                        )
                    {
                        blocks.insert(pos, block);
                    }
                }
            }
        }
        Ok(blocks)
    }

    fn validate_test_batch(tests_with_offsets: &[(TestSpec, [i32; 3])]) -> Result<&TestSpec> {
        let Some((first, _)) = tests_with_offsets.first() else {
            anyhow::bail!("cannot run an empty test batch");
        };
        if tests_with_offsets.len() > 1
            && let Some((test, _)) = tests_with_offsets
                .iter()
                .find(|(test, _)| test.requires_own_batch())
        {
            anyhow::bail!("test '{}' requires its own batch", test.name);
        }
        if tests_with_offsets
            .iter()
            .any(|(test, _)| test.world_config() != first.world_config())
        {
            anyhow::bail!("parallel tests must use the same world configuration");
        }
        Ok(first)
    }

    fn layout_center(tests_with_offsets: &[(TestSpec, [i32; 3])]) -> [f64; 3] {
        let (min, max) = tests_with_offsets.iter().fold(
            ([i32::MAX; 3], [i32::MIN; 3]),
            |(mut min, mut max), (test, offset)| {
                let region = test.cleanup_region();
                for axis in 0..3 {
                    min[axis] = min[axis].min(region[0][axis] + offset[axis]);
                    max[axis] = max[axis].max(region[1][axis] + offset[axis]);
                }
                (min, max)
            },
        );
        [
            f64::from((min[0] + max[0]).div_euclid(2)) + 0.5,
            64.0,
            f64::from((min[2] + max[2]).div_euclid(2)) + 0.5,
        ]
    }

    fn configure_batch_world(
        &mut self,
        first: &TestSpec,
        original_gamerules: &mut Vec<(String, String)>,
    ) -> Result<()> {
        let world_config = first.world_config();
        let mut gamerules: Vec<_> = world_config.gamerules.iter().collect();
        gamerules.sort_by_key(|(name, _)| *name);
        for (name, value) in gamerules {
            let original = adapter::query_gamerule(&self.bot, name)?;
            if original != value.to_string() {
                original_gamerules.push((name.clone(), original));
                self.bot
                    .send_command_synced(&format!("gamerule {name} {value}"))?;
            }
        }

        let game_time = adapter::query_gametime(&self.bot)?;
        let alignment_ticks = (20 - game_time % 20) % 20;
        match alignment_ticks {
            0 => {}
            1 => {
                tick::step_tick(&mut self.bot, false)?;
            }
            _ => {
                tick::sprint_ticks(&mut self.bot, alignment_ticks as u32, false)?;
            }
        }
        if alignment_ticks > 0 {
            let expected = game_time + alignment_ticks;
            let actual = adapter::query_gametime(&self.bot)?;
            anyhow::ensure!(
                actual == expected,
                "World setup advanced game time from {game_time} to {actual}, expected {expected}"
            );
        }
        self.bot
            .send_command_synced(&format!("time set {}", world_config.time))?;
        self.bot
            .send_command_synced(&format!("weather {}", world_config.weather))?;
        Ok(())
    }

    fn cleanup_test_area(&self, test: &TestSpec, offset: [i32; 3]) -> Result<()> {
        let region = test.cleanup_region();
        let min = self.apply_offset(region[0], offset);
        let max = self.apply_offset(region[1], offset);
        self.bot.send_command(&format!(
            "fill {} {} {} {} {} {} air",
            min[0], min[1], min[2], max[0], max[1], max[2]
        ))?;
        for entity_type in cleanup_entity_types(test) {
            self.bot.send_command(&format!(
                "kill @e[type={entity_type},x={},y={},z={},dx={},dy={},dz={}]",
                min[0],
                min[1],
                min[2],
                max[0] - min[0],
                max[1] - min[1],
                max[2] - min[2]
            ))?;
        }
        self.bot.sync_client_world()
    }

    fn create_batch_worlds(
        &self,
        tests_with_offsets: &[(TestSpec, [i32; 3])],
    ) -> Vec<MinecraftWorld> {
        tests_with_offsets
            .iter()
            .map(|(test, offset)| {
                let region = test.cleanup_region();
                MinecraftWorld {
                    bot: self.bot.clone(),
                    offset: *offset,
                    current_tick: 0,
                    entities: std::collections::HashMap::new(),
                    entity_bounds: Some([
                        self.apply_offset(region[0], *offset),
                        self.apply_offset(region[1], *offset),
                    ]),
                }
            })
            .collect()
    }

    fn create_batch_players(
        worlds: &mut [MinecraftWorld],
        tests_with_offsets: &[(TestSpec, [i32; 3])],
    ) -> Result<Vec<Option<Box<dyn FlintPlayer>>>> {
        tests_with_offsets
            .iter()
            .enumerate()
            .map(|(index, (spec, _))| {
                let Some(config) = spec.setup.as_ref().and_then(|setup| setup.player.as_ref())
                else {
                    return Ok(None);
                };
                let mut player = worlds[index].create_player();
                let minecraft_player = player
                    .as_any_mut()
                    .downcast_mut::<adapter::MinecraftPlayer>()
                    .ok_or_else(|| anyhow::anyhow!("unsupported FlintPlayer implementation"))?;
                for (slot, item) in &config.inventory {
                    minecraft_player.set_slot_checked(*slot, Some(item))?;
                }
                minecraft_player.select_hotbar_checked(config.selected_hotbar)?;
                minecraft_player.set_game_mode_checked(config.game_mode)?;
                Ok(Some(player))
            })
            .collect()
    }

    /// Run tests in parallel with merged timeline
    pub fn run_tests_parallel(
        &mut self,
        tests_with_offsets: &[(TestSpec, [i32; 3])],
        break_after_setup: bool,
    ) -> Result<Vec<TestResult>> {
        let first = Self::validate_test_batch(tests_with_offsets)?;
        self.bot.send_command_synced("tick freeze")?;
        let mut original_gamerules = Vec::new();
        let result = self
            .configure_batch_world(first, &mut original_gamerules)
            .and_then(|()| self.run_frozen_batch(tests_with_offsets, break_after_setup));

        // Restore the server's rules before resuming ticks, even if a test action aborted the batch.
        let mut restore = Ok(());
        for (name, value) in original_gamerules.into_iter().rev() {
            restore = restore.and(
                self.bot
                    .send_command_synced(&format!("gamerule {name} {value}")),
            );
        }
        restore = restore.and(self.bot.send_command_synced("tick unfreeze"));
        match (result, restore) {
            (Ok(output), restored) => restored.map(|()| output),
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(restore_error)) => Err(error.context(format!(
                "also failed to restore batch world: {restore_error}"
            ))),
        }
    }

    fn run_frozen_batch(
        &mut self,
        tests_with_offsets: &[(TestSpec, [i32; 3])],
        break_after_setup: bool,
    ) -> Result<Vec<TestResult>> {
        let verbose = self.verbose;

        if verbose {
            if tests_with_offsets.len() == 1 {
                println!(
                    "{} Running {}\n",
                    "→".blue().bold(),
                    tests_with_offsets[0].0.name
                );
            } else {
                println!(
                    "{} Running {} tests in parallel\n",
                    "→".blue().bold(),
                    tests_with_offsets.len()
                );
            }
        }

        // Open the events writer if --emit-events was passed.
        if let Some(events_path) = self.events_path.clone() {
            if tests_with_offsets.len() != 1 {
                anyhow::bail!(
                    "--emit-events requires exactly one test (got {}); pass a single test file",
                    tests_with_offsets.len()
                );
            }
            let offset = tests_with_offsets[0].1;
            self.events = Some(events::JsonlWriter::create(&events_path, offset)?);
        }

        // Build global merged timeline using flint-core
        let aggregate = TimelineAggregate::from_tests(tests_with_offsets);

        // The stable focus point is the center of the complete parallel layout. Parking
        // here keeps every test as close as possible to the client's loaded chunks.
        let layout_center = Self::layout_center(tests_with_offsets);

        if verbose {
            println!("  Global timeline: {} ticks", aggregate.max_tick);
            println!(
                "  {} unique tick steps with actions",
                aggregate.unique_tick_count()
            );
            if !aggregate.breakpoints.is_empty() {
                let mut sorted_breakpoints: Vec<_> = aggregate.breakpoints.iter().collect();
                sorted_breakpoints.sort();
                println!(
                    "  {} breakpoints at ticks: {:?}",
                    aggregate.breakpoints.len(),
                    sorted_breakpoints
                );
            }
            if break_after_setup {
                println!("  {} Break after setup enabled", "→".yellow());
            }
            println!();
        }

        self.bot.park_at(layout_center)?;
        self.forceload_regions(tests_with_offsets, true)?;

        // Clean all test areas before starting
        if verbose {
            println!("{} Cleaning all test areas...", "→".blue());
        }
        for (test, offset) in tests_with_offsets.iter() {
            self.cleanup_test_area(test, *offset)?;
        }

        // Break after setup if requested
        let mut stepping_mode = false;
        if break_after_setup {
            let should_continue = tick::wait_for_step(
                &mut self.bot,
                "After test setup (cleanup complete, time frozen)",
            )?;
            stepping_mode = !should_continue;
        }

        // Emit `run_started` and pre-compute the scan AABB in world coords.
        let scan_bounds: Option<([i32; 3], [i32; 3])> = if self.events.is_some() {
            let (test, offset) = &tests_with_offsets[0];
            let region = test.cleanup_region();
            let world_min = self.apply_offset(region[0], *offset);
            let world_max = self.apply_offset(region[1], *offset);
            if let Some(events) = self.events.as_mut() {
                events.run_started(&test.name, [world_min, world_max])?;
            }
            Some((world_min, world_max))
        } else {
            None
        };

        // Track results per test: (passed_assertions, failed_assertions)
        let mut test_results: Vec<(usize, usize)> = vec![(0, 0); tests_with_offsets.len()];

        let mut results: Vec<_> = tests_with_offsets
            .iter()
            .map(|(test, offset)| {
                let mut result = TestResult::new(test.name.clone()).with_offset(*offset);
                result.minecraft_ids.clone_from(&test.minecraft_ids);
                result
            })
            .collect();

        // Track which tests have been cleaned up
        let mut tests_cleaned: Vec<bool> = vec![false; tests_with_offsets.len()];

        let mut test_max_ticks = vec![0_u32; tests_with_offsets.len()];
        let mut remaining_actions = vec![0; tests_with_offsets.len()];
        for (tick, entries) in &aggregate.timeline {
            for (test_idx, _, _) in entries {
                test_max_ticks[*test_idx] = test_max_ticks[*test_idx].max(*tick);
                remaining_actions[*test_idx] += 1;
            }
        }

        let show_progress = !verbose && !self.quiet;
        let fail_fast = self.fail_fast;

        // Initialize per-test worlds and players using the trait model
        let mut worlds = self.create_batch_worlds(tests_with_offsets);
        let mut players = Self::create_batch_players(&mut worlds, tests_with_offsets)?;

        // Execute merged timeline
        let mut current_tick = 0;
        while current_tick <= aggregate.max_tick {
            if let Some(entries) = aggregate.timeline.get(&current_tick) {
                for (test_idx, entry, value_idx) in entries {
                    let (test, _) = &tests_with_offsets[*test_idx];
                    let world = &mut worlds[*test_idx];
                    let player = &mut players[*test_idx];
                    let result = &mut results[*test_idx];
                    remaining_actions[*test_idx] -= 1;

                    match self.execute_action(world, player, current_tick, entry, *value_idx) {
                        Ok(ActionOutcome::AssertPassed) => {
                            test_results[*test_idx].0 += 1;
                            result.add_assertion(AssertionResult::Success(current_tick));
                            if let Some(events) = self.events.as_mut()
                                && let ActionType::Assert { checks } = &entry.action_type
                            {
                                for check in checks {
                                    let AssertType::Block(block_check) = check else {
                                        anyhow::bail!(
                                            "TODO: emit events for AssertType::Inventory not yet implemented"
                                        );
                                    };
                                    events.emit_assert(
                                        current_tick,
                                        block_check.pos,
                                        true,
                                        None,
                                        None,
                                    )?;
                                }
                            }
                        }
                        Ok(ActionOutcome::Action) => {}
                        Ok(ActionOutcome::AssertFailed(details)) => {
                            test_results[*test_idx].1 += 1;
                            for detail in details {
                                if verbose {
                                    println!(
                                        "    {} [{}] Tick {}: expected {}, got {}",
                                        "✗".red().bold(),
                                        test.name,
                                        current_tick,
                                        String::from(detail.expected()).green(),
                                        String::from(detail.actual()).red()
                                    );
                                }
                                if let Some(events) = self.events.as_mut()
                                    && let AssertPosition::Coordinate { x, y, z } =
                                        detail.position()
                                {
                                    let expected: String = detail.expected().into();
                                    let actual: String = detail.actual().into();
                                    events.emit_assert(
                                        current_tick,
                                        [x, y, z],
                                        false,
                                        Some(&expected),
                                        Some(&actual),
                                    )?;
                                }
                                result.add_assertion(AssertionResult::Failure(detail));
                            }
                            result.success = false;
                            if fail_fast {
                                break;
                            }
                        }
                        Err(e) => {
                            test_results[*test_idx].1 += 1;
                            result.success = false;
                            result
                                .failure_reason
                                .get_or_insert_with(|| format!("Tick {current_tick} — {e:#}"));
                            if verbose {
                                println!(
                                    "    {} [{}] Tick {}: {}",
                                    "✗".red().bold(),
                                    test.name,
                                    current_tick,
                                    e.to_string().red()
                                );
                            }
                            if fail_fast {
                                break;
                            }
                        }
                    }
                }
            }

            // Break out of the timeline loop on first failure
            if fail_fast && test_results.iter().any(|(_, failed)| *failed > 0) {
                break;
            }

            // Clean up tests that have completed
            for test_idx in 0..tests_with_offsets.len() {
                if !tests_cleaned[test_idx] && current_tick > test_max_ticks[test_idx] {
                    let (test, offset) = &tests_with_offsets[test_idx];
                    if verbose {
                        println!(
                            "\n{} Cleaning up test [{}] (completed at tick {})...",
                            "→".blue(),
                            test.name,
                            test_max_ticks[test_idx]
                        );
                    }
                    self.cleanup_test_area(test, *offset)?;
                    tests_cleaned[test_idx] = true;
                    players[test_idx] = None;
                    self.bot.park_at(layout_center)?;
                }
            }

            // Check for breakpoint
            if (self.enable_breakpoints && aggregate.breakpoints.contains(&current_tick))
                || stepping_mode
            {
                let should_continue = tick::wait_for_step(
                    &mut self.bot,
                    &format!("End of tick {} (before step to next tick)", current_tick),
                )?;
                stepping_mode = !should_continue;
            }

            // Advance to next tick.
            if let Some((scan_min, scan_max)) = scan_bounds {
                tick::step_tick(&mut self.bot, verbose)?;
                let world_blocks = self.scan_region(scan_min, scan_max)?;
                if let Some(events) = self.events.as_mut() {
                    events.emit_tick(current_tick, world_blocks)?;
                }
                current_tick += 1;
            } else if current_tick < aggregate.max_tick {
                if stepping_mode {
                    tick::step_tick(&mut self.bot, verbose)?;
                    current_tick += 1;
                } else {
                    let next_event_tick = aggregate
                        .next_event_tick(current_tick)
                        .unwrap_or(aggregate.max_tick + 1);

                    let ticks_to_sprint = if next_event_tick <= aggregate.max_tick {
                        next_event_tick - current_tick
                    } else {
                        aggregate.max_tick - current_tick
                    };

                    if ticks_to_sprint == 1 {
                        tick::step_tick(&mut self.bot, verbose)?
                    } else if ticks_to_sprint > 1 {
                        tick::sprint_ticks(&mut self.bot, ticks_to_sprint, verbose)?
                    } else {
                        0
                    };

                    current_tick += ticks_to_sprint;
                }
            } else {
                current_tick += 1;
            }

            // Update tick counts in the FlintWorld adapter instances
            for world in &mut worlds {
                world.current_tick = current_tick as u64;
            }

            // Update progress bar in non-verbose mode
            if show_progress {
                print_progress_bar(current_tick.min(aggregate.max_tick), aggregate.max_tick);
            }
        }

        // Clear progress bar line
        if show_progress {
            println!();
        }

        // Emit run_completed
        if let Some(events) = self.events.as_mut() {
            let asserts_passed: u32 = test_results.iter().map(|(p, _)| *p as u32).sum();
            let asserts_failed: u32 = test_results.iter().map(|(_, f)| *f as u32).sum();
            events.run_completed(asserts_passed, asserts_failed)?;
        }

        // Clean up remaining tests while their chunks are still force-loaded.
        for test_idx in 0..tests_with_offsets.len() {
            if !tests_cleaned[test_idx] {
                let (test, offset) = &tests_with_offsets[test_idx];
                if verbose {
                    println!(
                        "\n{} Cleaning up remaining test [{}]...",
                        "→".blue(),
                        test.name
                    );
                }
                self.cleanup_test_area(test, *offset)?;
                tests_cleaned[test_idx] = true;
                players[test_idx] = None;
                self.bot.park_at(layout_center)?;
            }
        }

        // Release the chunks only after cleanup has completed.
        self.forceload_regions(tests_with_offsets, false)?;

        for (idx, result) in results.iter_mut().enumerate() {
            result.total_ticks = current_tick.min(test_max_ticks[idx]);
            if result.success && remaining_actions[idx] > 0 {
                result.skipped = true;
                result.skip_reason = Some("Stopped by --fail-fast".to_owned());
            }
            if !result.success && result.failure_reason.is_none() {
                result.failure_reason = Some(format!("{} assertions failed", test_results[idx].1));
            }
            if verbose {
                let (passed, failed) = test_results[idx];
                let (symbol, status) = if result.skipped {
                    ("→".yellow(), "skipped")
                } else if result.success {
                    ("✓".green(), "passed")
                } else {
                    ("✗".red(), "failed")
                };
                println!(
                    "\n  {} [{}] Test {}: {} passed, {} failed",
                    symbol.bold(),
                    result.test_name,
                    status,
                    passed,
                    failed
                );
            }
        }

        // Send test results summary to chat
        let total_passed = results.iter().filter(|r| r.success && !r.skipped).count();
        let total_failed = results.iter().filter(|r| !r.success).count();
        let summary = format!(
            "Tests complete: {}/{} passed, {} failed",
            total_passed,
            results.len(),
            total_failed
        );
        self.bot.send_command_synced(&format!("say {}", summary))?;

        // Send individual test results to chat
        for result in &results {
            let status = if result.skipped {
                "SKIP"
            } else if result.success {
                "PASS"
            } else {
                "FAIL"
            };
            let msg = format!("say [{}] {}", status, result.test_name);
            self.bot.send_command_synced(&msg)?;
        }

        // A virtual player may have left the shared bot inside a test region. Park the
        // physical bot at the layout center after every run, including playerless runs.
        self.bot.park_at(layout_center)?;

        Ok(results)
    }

    fn execute_action(
        &mut self,
        world: &mut MinecraftWorld,
        player: &mut Option<Box<dyn FlintPlayer>>,
        tick: u32,
        entry: &TimelineEntry,
        value_idx: usize,
    ) -> Result<ActionOutcome> {
        actions::execute_action(world, player, tick, entry, value_idx, self.verbose)
    }
}

/// Print a progress bar to stdout
fn print_progress_bar(current: u32, total: u32) {
    if total == 0 {
        return;
    }
    let ratio = current as f64 / total as f64;
    let filled = (ratio * PROGRESS_BAR_WIDTH as f64) as usize;
    let empty = PROGRESS_BAR_WIDTH - filled;

    let bar = format!(
        "\r[{}{}] {}/{}",
        "█".repeat(filled),
        " ".repeat(empty),
        format_number(current),
        format_number(total),
    );
    print!("{} ticks", bar);
    let _ = std::io::stdout().flush();
}

/// Format a number with comma separators (e.g., 1247 -> "1,247")
pub fn format_number(n: u32) -> String {
    let s = n.to_string();
    let mut result = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(c);
    }
    result
}
