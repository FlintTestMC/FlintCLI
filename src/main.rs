mod bot;
mod executor;
mod report;
mod spatial_batch;

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, ValueEnum};
use clap_complete::Shell;
use colored::Colorize;
use flint_core::format;
use flint_core::format::{format_number, print_concise_summary, print_test_summary};
use flint_core::loader::TestLoader;
use flint_core::spatial::{group_tests_for_execution, pair_tests_with_offsets};
use flint_core::test_spec::{ActionType, TestSpec};
use spatial_batch::split_tests_by_simulation_distance;
use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU32;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;
use tracing_subscriber::EnvFilter;

/// Output format for test results
#[derive(Debug, Clone, Copy, Default, ValueEnum)]
enum OutputFormat {
    /// Human-readable colored output (default)
    #[default]
    Pretty,
    /// Machine-readable JSON
    Json,
    /// Test Anything Protocol v13
    Tap,
    /// JUnit XML
    Junit,
}

// Constants
const CHUNK_SIZE: usize = 100;
const SEPARATOR_WIDTH: usize = 60;

/// Print a separator line
fn print_separator() {
    println!("{}", "═".repeat(SEPARATOR_WIDTH).dimmed());
}

/// Print chunk header
fn print_chunk_header(chunk_idx: usize, total_chunks: usize, chunk_len: usize) {
    println!(
        "{} {} Chunk {}/{} ({} tests)",
        "═".repeat(SEPARATOR_WIDTH).dimmed(),
        "→".blue().bold(),
        chunk_idx + 1,
        total_chunks,
        chunk_len,
    );
    print_separator();
    println!();
}

// ─────────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(name = "flintmc")]
#[command(about = "Minecraft server testing framework", long_about = None)]
struct Args {
    /// Path to test file or directory
    #[arg(value_name = "PATH")]
    path: Option<PathBuf>,

    /// Server address (e.g., localhost:25565)
    #[arg(short, long)]
    server: Option<String>,

    /// Recursively search directories for test files
    #[arg(short, long)]
    recursive: bool,

    /// Break after test setup (cleanup phase) to allow manual inspection
    #[arg(long)]
    break_after_setup: bool,

    /// Filter tests by tags (can be specified multiple times)
    #[arg(short = 't', long = "tag")]
    tags: Vec<String>,

    /// Interactive mode: listen for chat commands (!search, !run, !run-all, !run-tags)
    #[arg(short = 'i', long)]
    interactive: bool,

    /// Start interactive mode and immediately begin recording a test with this name
    #[arg(long, value_name = "NAME")]
    record: Option<String>,

    /// Verbose output: show all per-action details during test execution
    #[arg(short, long)]
    verbose: bool,

    /// Quiet mode: suppress progress bar
    #[arg(short, long)]
    quiet: bool,

    /// Stop after the first test failure
    #[arg(long)]
    fail_fast: bool,

    /// Run the suite N times, shuffling test order before batching each round
    #[arg(long, default_value = "1", value_name = "N", conflicts_with_all = ["interactive", "record", "list"])]
    repeat: NonZeroU32,

    /// Shuffle with this seed to reproduce a round's test order
    #[arg(long, value_name = "SEED", conflicts_with_all = ["interactive", "record", "list"])]
    shuffle_seed: Option<u64>,

    /// List discovered tests and exit
    #[arg(long)]
    list: bool,

    /// Show what would be run without connecting to the server
    #[arg(long)]
    dry_run: bool,

    /// Output format for test results
    #[arg(long, value_enum, default_value_t = OutputFormat::Pretty)]
    format: OutputFormat,

    /// Generate shell completions and exit
    #[arg(long, value_enum)]
    completions: Option<Shell>,

    /// Emit per-tick state diffs as JSONL to PATH (single-test only).
    /// Each line is one event: run_started, tick, assert, or run_completed.
    /// Coordinates are emitted in test-local space.
    #[arg(long, value_name = "PATH")]
    emit_events: Option<PathBuf>,
}

#[derive(Clone, Copy)]
struct ShuffledRound {
    number: u32,
    seed: u64,
}

impl fmt::Display for ShuffledRound {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Round {} (shuffle seed {})",
            self.number, self.seed
        )
    }
}

impl Args {
    fn rounds(&self) -> impl Iterator<Item = Option<ShuffledRound>> {
        let count = self.repeat.get();
        let seed = self
            .shuffle_seed
            .or_else(|| (count > 1).then(|| fastrand::u64(..)));
        (1..=count).map(move |number| {
            seed.map(|seed| ShuffledRound {
                number,
                seed: seed.wrapping_add(u64::from(number - 1)),
            })
        })
    }
}

fn test_order<T>(tests: &[T], round: Option<ShuffledRound>) -> Vec<&T> {
    let mut order: Vec<_> = tests.iter().collect();
    if let Some(round) = round {
        fastrand::Rng::with_seed(round.seed).shuffle(&mut order);
    }
    order
}

fn initialize_logging() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
}

fn generate_completions(shell: Shell) {
    clap_complete::generate(
        shell,
        &mut Args::command(),
        "flintmc",
        &mut std::io::stdout(),
    );
}

fn create_test_loader(args: &Args) -> Result<TestLoader> {
    match args.path.as_deref() {
        Some(path) => {
            if args.verbose {
                println!("{} Loading tests from {}...", "→".blue(), path.display());
            }
            TestLoader::new(path, args.recursive).with_context(|| {
                format!(
                    "Failed to initialize test loader for path: {}",
                    path.display()
                )
            })
        }
        None => {
            let path = Path::new("FlintBenchmark/tests");
            TestLoader::new(path, true).with_context(|| {
                format!(
                    "Failed to initialize test loader for default path: {}",
                    path.display()
                )
            })
        }
    }
}

fn collect_test_files(args: &Args, loader: &TestLoader) -> Result<Vec<PathBuf>> {
    if args.tags.is_empty() {
        loader
            .collect_all_test_files()
            .context("Failed to collect test files")
    } else {
        if args.verbose {
            println!("{} Filtering by tags: {:?}", "→".blue(), args.tags);
        }
        Ok(loader.collect_by_tags(&args.tags))
    }
}

fn require_discovered_tests(args: &Args, test_files: &[PathBuf], interactive: bool) -> Result<()> {
    if !test_files.is_empty() || interactive {
        return Ok(());
    }
    let location = if !args.tags.is_empty() {
        format!("with tags: {:?}", args.tags)
    } else if let Some(path) = args.path.as_ref() {
        format!("at: {}", path.display())
    } else {
        "at default path: FlintBenchmark/tests".to_string()
    };
    anyhow::bail!("No test files found {location}")
}

fn print_test_list(test_files: &[PathBuf]) {
    for test_file in test_files {
        match TestSpec::from_file(test_file, false) {
            Ok(test) => println!("{}", test.name),
            Err(error) => eprintln!(
                "{} Failed to load test {}: {}",
                "Error:".red().bold(),
                test_file.display(),
                error
            ),
        }
    }
}

fn print_dry_run(test_files: &[&PathBuf]) {
    let batches: Vec<_> = test_files
        .chunks(CHUNK_SIZE)
        .flat_map(|chunk| {
            let tests = chunk
                .iter()
                .filter_map(|test_file| match TestSpec::from_file(test_file, false) {
                    Ok(test) => Some(test),
                    Err(error) => {
                        eprintln!(
                            "{} Failed to load test {}: {}",
                            "Error:".red().bold(),
                            test_file.display(),
                            error
                        );
                        None
                    }
                })
                .collect();
            group_tests_for_execution(tests)
        })
        .collect();
    let test_count: usize = batches.iter().map(Vec::len).sum();
    let batch_count = batches.len();
    println!(
        "{} tests in {} planned batches\n",
        format_number(test_count),
        batch_count
    );
    for (batch_idx, batch) in batches.into_iter().enumerate() {
        println!(
            "Batch {}/{} ({} tests)",
            batch_idx + 1,
            batch_count,
            batch.len()
        );
        for (test, offset) in pair_tests_with_offsets(batch) {
            let assertions = test
                .timeline
                .iter()
                .filter(|entry| matches!(entry.action_type, ActionType::Assert { .. }))
                .count();
            let tags = if test.tags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", test.tags.join(", "))
            };
            println!(
                "  {} ({}t, {}a, offset [{},{},{}]){}",
                test.name,
                test.max_tick(),
                assertions,
                offset[0],
                offset[1],
                offset[2],
                tags.dimmed()
            );
        }
    }
}

fn configured_executor(
    args: &Args,
    test_count: usize,
    interactive: bool,
) -> Result<executor::TestExecutor> {
    let mut executor = executor::TestExecutor::new();
    executor.set_verbose(args.verbose);
    executor.set_quiet(args.quiet || !matches!(args.format, OutputFormat::Pretty));
    executor.set_fail_fast(args.fail_fast);
    executor.set_enable_breakpoints(interactive);
    if let Some(path) = args.emit_events.clone() {
        if test_count != 1 {
            anyhow::bail!("--emit-events requires exactly one test file (got {test_count})");
        }
        executor.set_events_path(path);
    }
    Ok(executor)
}

fn run_interactive_mode(
    args: &Args,
    server: &str,
    executor: &mut executor::TestExecutor,
    loader: &mut TestLoader,
) -> Result<()> {
    println!(
        "{} Interactive mode enabled - listening for chat commands",
        "→".yellow().bold()
    );
    println!("  Commands: !search, !run, !run-all, !run-tags, !list, !reload, !help, !stop");
    println!("  During tests: type 's' to step, 'c' to continue\n");
    println!("{} Connecting to {}...", "→".blue(), server);
    executor.connect(server)?;
    println!("{} Connected successfully\n", "✓".green());
    if let Some(record_name) = args.record.as_deref() {
        executor.start_recording(record_name, loader, None)?;
    }
    executor.interactive_mode(loader)
}

fn main() -> Result<()> {
    initialize_logging();
    let args = Args::parse();

    if let Some(shell) = args.completions {
        generate_completions(shell);
        return Ok(());
    }

    if args.repeat.get() > 1 && args.emit_events.is_some() {
        anyhow::bail!("--emit-events supports only one round");
    }

    let verbose = args.verbose;

    if verbose {
        println!("{}", "FlintMC - Minecraft Testing Framework".green().bold());
        println!();
    }

    let mut test_loader = create_test_loader(&args)?;
    let mut test_files = collect_test_files(&args, &test_loader)?;
    if args.repeat.get() > 1 || args.shuffle_seed.is_some() {
        test_files.sort();
    }
    let interactive_mode = args.interactive || args.record.is_some();
    require_discovered_tests(&args, &test_files, interactive_mode)?;

    if verbose && !interactive_mode {
        println!("Found {} test file(s)\n", test_files.len());
    }

    if args.list {
        print_test_list(&test_files);
        return Ok(());
    }

    if args.dry_run {
        for round in args.rounds() {
            if let Some(round) = round {
                println!("{round}\n");
            }
            print_dry_run(&test_order(&test_files, round));
        }
        return Ok(());
    }

    let server = args
        .server
        .as_deref()
        .context("--server is required when running tests")?;
    let mut executor = configured_executor(&args, test_files.len(), interactive_mode)?;

    // Interactive mode: enter command loop
    if interactive_mode {
        return run_interactive_mode(&args, server, &mut executor, &mut test_loader);
    }

    // Parse every file before connecting so a bad file reports all errors up front
    let mut parsed_tests = Vec::with_capacity(test_files.len());
    let mut load_errors = 0;
    for test_file in test_files {
        match TestSpec::from_file(&test_file, false) {
            Ok(test) => parsed_tests.push((test, test_file)),
            Err(e) => {
                load_errors += 1;
                eprintln!(
                    "{} Failed to load test {}: {}",
                    "Error:".red().bold(),
                    test_file.display(),
                    e
                );
            }
        }
    }
    if load_errors > 0 {
        anyhow::bail!("{load_errors} test file(s) failed to load");
    }

    if verbose {
        println!("{} Connecting to {}...", "→".blue(), server);
    }
    executor.connect(server)?;
    let effective_chunk_distance = executor.bot.effective_chunk_distance()?;
    let (view_distance, simulation_distance) = executor.bot.detected_distances();
    if verbose {
        println!(
            "{} Connected successfully (view: {}, simulation: {}, effective: {})\n",
            "✓".green(),
            view_distance,
            simulation_distance,
            effective_chunk_distance
        );
    }

    let start_time = Instant::now();
    let mut report = report::Report::new();
    let mut run_error = None;
    for round in args.rounds() {
        if let Some(round) = round {
            eprintln!("{round}");
        }
        let order = test_order(&parsed_tests, round);
        if let Err(error) = run_round(
            &mut executor,
            &args,
            &order,
            round,
            effective_chunk_distance,
            &mut report,
        ) {
            run_error = Some(error);
            break;
        }
        if args.fail_fast && report.results.iter().any(|result| !result.success) {
            break;
        }
    }

    let elapsed = start_time.elapsed();
    let report_dir = Path::new("log");
    if let Some(error) = run_error {
        if !report.results.is_empty() {
            if let Err(write_error) = report.write(report_dir, elapsed) {
                return Err(error.context(format!(
                    "Also failed to write test reports: {write_error:#}"
                )));
            }
            eprintln!(
                "Partial test reports written to log/flint_report.md and log/flint_summary.json"
            );
        }
        return Err(error);
    }
    report.write(report_dir, elapsed)?;
    eprintln!("Test reports written to log/flint_report.md and log/flint_summary.json");

    match args.format {
        OutputFormat::Pretty => {
            if verbose {
                print_test_summary(&report.results, SEPARATOR_WIDTH);
            } else {
                print_concise_summary(&report.results, elapsed);
            }
            for (name, url) in report.failure_links() {
                println!(
                    "[{}] Open in FlintViz: {}",
                    name.bold(),
                    url.underline().blue()
                );
            }
        }
        OutputFormat::Json => format::print_json(&report.results, elapsed),
        OutputFormat::Tap => format::print_tap(&report.results),
        OutputFormat::Junit => format::print_junit(&report.results, elapsed),
    }

    if report.results.iter().any(|result| !result.success) {
        std::process::exit(1);
    }

    Ok(())
}

fn run_round(
    executor: &mut executor::TestExecutor,
    args: &Args,
    order: &[&(TestSpec, PathBuf)],
    round: Option<ShuffledRound>,
    effective_chunk_distance: u32,
    report: &mut report::Report,
) -> Result<()> {
    let total_tests = order.len();
    let chunks = order.chunks(CHUNK_SIZE);
    let total_chunks = chunks.len();
    let verbose = args.verbose;
    if verbose {
        println!(
            "{} Running {} tests in {} chunk(s) of up to {}\n",
            "→".blue().bold(),
            total_tests,
            total_chunks,
            CHUNK_SIZE
        );
    } else {
        eprintln!("Running {} tests...", format_number(total_tests));
    }

    for (chunk_idx, chunk) in chunks.enumerate() {
        if verbose {
            print_chunk_header(chunk_idx, total_chunks, chunk.len());
        }

        let mut chunk_specs = Vec::with_capacity(chunk.len());
        let mut sources: HashMap<_, Vec<_>> = HashMap::new();
        for &(test, test_file) in chunk {
            sources
                .entry(test.name.as_str())
                .or_default()
                .push((test.world_config(), test_file));
            chunk_specs.push(test.clone());
        }

        let batches: Vec<_> = group_tests_for_execution(chunk_specs)
            .into_iter()
            .flat_map(|tests| split_tests_by_simulation_distance(tests, effective_chunk_distance))
            .collect();

        let batch_count = batches.len();
        for (batch_idx, batch) in batches.into_iter().enumerate() {
            if verbose && batch_count > 1 {
                println!(
                    "  {} Batch {}/{} ({} tests)",
                    "→".blue(),
                    batch_idx + 1,
                    batch_count,
                    batch.len()
                );
            }

            executor.bot.reset_to_test_origin()?;
            let tests_with_offsets = pair_tests_with_offsets(batch);
            if verbose {
                for (test_index, (_, offset)) in tests_with_offsets.iter().enumerate() {
                    println!(
                        "  {} Test {} (offset: [{}, {}, {}])",
                        "→".blue(),
                        format!("[{}/{}]", test_index + 1, tests_with_offsets.len()).dimmed(),
                        offset[0],
                        offset[1],
                        offset[2]
                    );
                }
                println!();
            }

            let results =
                executor.run_tests_parallel(&tests_with_offsets, args.break_after_setup)?;
            let failed = results.iter().any(|result| !result.success);
            for ((spec, _), result) in tests_with_offsets.iter().zip(results) {
                // Batching preserves the order of tests within a name and world configuration.
                let candidates = sources.get_mut(spec.name.as_str()).unwrap();
                let index = candidates
                    .iter()
                    .position(|(world, _)| *world == spec.world_config())
                    .unwrap();
                let (_, path) = candidates.remove(index);
                report.add(result, spec, path, round)?;
            }

            if args.fail_fast && failed {
                return Ok(());
            }
        }

        if verbose && chunk_idx + 1 < total_chunks {
            println!(
                "\n{} Chunk {}/{} complete ({} tests). Moving to next chunk...\n",
                "✓".green().bold(),
                chunk_idx + 1,
                total_chunks,
                chunk.len()
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Args, test_order};
    use clap::Parser;

    #[test]
    fn shuffle_seed_replays_a_repeat_round() {
        let args =
            Args::try_parse_from(["flintmc", "--repeat", "3", "--shuffle-seed", "21"]).unwrap();
        let rounds = args.rounds().collect::<Vec<_>>();
        let replay = Args::try_parse_from(["flintmc", "--shuffle-seed", "22"]).unwrap();
        let tests = (0..100).collect::<Vec<_>>();

        let first = test_order(&tests, rounds[0]);
        let second = test_order(&tests, rounds[1]);
        assert_ne!(first, second);
        assert_eq!(second, test_order(&tests, replay.rounds().next().unwrap()));
        let mut members = second;
        members.sort_unstable();
        assert_eq!(members, tests.iter().collect::<Vec<_>>());
    }
}
