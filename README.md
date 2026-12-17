# FlintCLI

A command-line tool for running [Flint](https://github.com/FlintTestMC/flint-core) tests against Minecraft servers. Connects via [Azalea](https://github.com/azalea-rs/azalea) and executes tests deterministically using Minecraft's `/tick` command.

## About Flint

**Flint** is a Minecraft testing framework with two main components:

- **[flint-core](https://github.com/FlintTestMC/flint-core)**: Core library for test specifications, parsing, loading, and spatial utilities.
- **FlintCLI** (this project): CLI tool that runs tests against live servers via Azalea.

## Requirements

- Rust nightly (the compatible version is pinned in `rust-toolchain.toml`)
- Minecraft Java Edition 26.3 server
- Bot needs operator permissions on the server

## Installation

```bash
cargo build --release
```

## Quick start

Run all tests in a directory:
```bash
flintmc example_tests/ -s localhost:25565 -r
```

Run a single test:
```bash
flintmc example_tests/basic_placement.json -s localhost:25565
```

Filter by tags:
```bash
flintmc -s localhost:25565 -t redstone
```

Enter interactive mode (in-game chat commands, test recording):
```bash
flintmc -s localhost:25565 -i
```

See **[USAGE.md](USAGE.md)** for the full reference: all flags, output modes, interactive commands, test recording guide, and test format specification.

## Debugging and Visualization

### Test reports

Each command-line test run writes two files under `log/` in the current directory.

- `log/flint_report.md` lists failures with their source file, expected and actual results, and a clickable **Open in FlintViz** link for assertion failures.
- `log/flint_summary.json` uses Steel Flint's `name`, `ids`, and `success` fields and includes the failure link when available.

The default terminal output prints the same links. The GitHub Actions run publishes the Markdown report in the job summary and uploads both files as artifacts.

By default, the visualizer URL uses the hosted FlintViz application. You can customize this by setting the `FLINT_VIZ_URL` environment variable:

```bash
FLINT_VIZ_URL="http://your-viz-host:5173" flintmc example_tests/ -s localhost:25565
```

## License

MIT
