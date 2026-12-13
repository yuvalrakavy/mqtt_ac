//! Standalone CoolMaster emulator binary (`coolmaster-emulator`).
//!
//! ```text
//! coolmaster-emulator --listen 127.0.0.1:10102 --units <file.toml> [--control <file.toml>]
//!     [--ambient <C>] [--step-interval <ms>] [--step <C>] [--connection-cap <n>] [--down]
//! ```
//!
//! Built on [`mqtt_ac::emulator`] — the same protocol core the test suite uses. Listens strictly
//! on `127.0.0.1`, serves multiple TCP clients concurrently, slowly moves room temperatures
//! towards setpoints (while on) or ambient (while off), and polls an optional TOML control file
//! to toggle down mode, command refusals, unit faults, or power-loss omissions.

use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use mqtt_ac::emulator::{
    parse_control_toml, parse_loopback_listen, parse_units_toml, ControlConfig, FakeCoolmaster, BINARY_CONNECTION_CAP, MAX_ROOM_C,
    MIN_ROOM_C,
};
use tokio::signal::unix::{signal, SignalKind};

const DEFAULT_LISTEN: &str = "127.0.0.1:10102";
const CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(200);

const USAGE: &str = "\
Usage: coolmaster-emulator --units <file> [options]

Options:
  --listen <127.0.0.1:port>  TCP address to bind (127.0.0.1 only, default 127.0.0.1:10102)
  --units <file>             TOML file defining initial indoor units (required)
  --control <file>           Optional TOML control file polled for down/refuse/faults/omit
  --ambient <celsius>        Override ambient temperature in °C (default from units file or 26.0)
  --step-interval <ms>       Override room temperature tick interval in milliseconds
  --step <celsius>           Override room temperature step per tick in °C
  --connection-cap <n>       Maximum total TCP connections accepted (default 1000)
  --down                     Start in down mode (accept then close)
  -h, --help                 Show this help message
";

struct Cli {
    listen: SocketAddr,
    units: PathBuf,
    control: Option<PathBuf>,
    ambient: Option<f64>,
    step_interval_ms: Option<u64>,
    step_c: Option<f64>,
    connection_cap: usize,
    down: bool,
}

enum ParseOutcome {
    Run(Cli),
    Help,
    UsageError(String),
}

fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("`{flag}` requires a value"))
}

fn parse_cli(args: impl IntoIterator<Item = String>) -> ParseOutcome {
    let mut iter = args.into_iter().skip(1);
    let mut listen_str = DEFAULT_LISTEN.to_owned();
    let mut units: Option<PathBuf> = None;
    let mut control: Option<PathBuf> = None;
    let mut ambient: Option<f64> = None;
    let mut step_interval_ms: Option<u64> = None;
    let mut step_c: Option<f64> = None;
    let mut connection_cap = BINARY_CONNECTION_CAP;
    let mut down = false;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return ParseOutcome::Help,
            "--listen" => match next_value(&mut iter, "--listen") {
                Ok(v) => listen_str = v,
                Err(e) => return ParseOutcome::UsageError(e),
            },
            "--units" => match next_value(&mut iter, "--units") {
                Ok(v) => units = Some(PathBuf::from(v)),
                Err(e) => return ParseOutcome::UsageError(e),
            },
            "--control" => match next_value(&mut iter, "--control") {
                Ok(v) => control = Some(PathBuf::from(v)),
                Err(e) => return ParseOutcome::UsageError(e),
            },
            "--ambient" => match next_value(&mut iter, "--ambient").and_then(|v| {
                v.parse::<f64>().map_err(|_| format!("`--ambient`: `{v}` is not a number")).and_then(|n| {
                    if n.is_finite() && (MIN_ROOM_C..=MAX_ROOM_C).contains(&n) {
                        Ok(n)
                    } else {
                        Err(format!("`--ambient`: {n} must be between {MIN_ROOM_C} and {MAX_ROOM_C}"))
                    }
                })
            }) {
                Ok(v) => ambient = Some(v),
                Err(e) => return ParseOutcome::UsageError(e),
            },
            "--step-interval" => match next_value(&mut iter, "--step-interval").and_then(|v| {
                v.parse::<u64>().map_err(|_| format!("`--step-interval`: `{v}` is not a millisecond integer")).and_then(|n| {
                    if n >= 10 {
                        Ok(n)
                    } else {
                        Err("`--step-interval` must be at least 10 ms".to_owned())
                    }
                })
            }) {
                Ok(v) => step_interval_ms = Some(v),
                Err(e) => return ParseOutcome::UsageError(e),
            },
            "--step" => match next_value(&mut iter, "--step").and_then(|v| {
                v.parse::<f64>().map_err(|_| format!("`--step`: `{v}` is not a number")).and_then(|n| {
                    if n.is_finite() && n > 0.0 && n <= 10.0 {
                        Ok(n)
                    } else {
                        Err(format!("`--step`: {n} must be in (0, 10]"))
                    }
                })
            }) {
                Ok(v) => step_c = Some(v),
                Err(e) => return ParseOutcome::UsageError(e),
            },
            "--connection-cap" => match next_value(&mut iter, "--connection-cap").and_then(|v| {
                v.parse::<usize>().map_err(|_| format!("`--connection-cap`: `{v}` is not a positive integer")).and_then(|n| {
                    if n > 0 {
                        Ok(n)
                    } else {
                        Err("`--connection-cap` must be > 0".to_owned())
                    }
                })
            }) {
                Ok(v) => connection_cap = v,
                Err(e) => return ParseOutcome::UsageError(e),
            },
            "--down" => down = true,
            other => return ParseOutcome::UsageError(format!("unknown option `{other}`")),
        }
    }

    let listen = match parse_loopback_listen(&listen_str) {
        Ok(addr) => addr,
        Err(e) => return ParseOutcome::UsageError(e),
    };
    let Some(units) = units else {
        return ParseOutcome::UsageError("`--units` is required".to_owned());
    };
    ParseOutcome::Run(Cli { listen, units, control, ambient, step_interval_ms, step_c, connection_cap, down })
}

fn read_control_file(path: &Path, base_down: bool) -> Result<ControlConfig, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_control_toml(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ControlConfig { down: base_down, ..ControlConfig::default() }),
        Err(e) => Err(format!("could not read {}: {e}", path.display())),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match parse_cli(std::env::args()) {
        ParseOutcome::Run(cli) => cli,
        ParseOutcome::Help => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        ParseOutcome::UsageError(problem) => {
            eprintln!("coolmaster-emulator: {problem}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    let units_text = match std::fs::read_to_string(&cli.units) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("coolmaster-emulator: could not read {}: {e}", cli.units.display());
            return ExitCode::from(2);
        }
    };
    let cfg = match parse_units_toml(&units_text) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("coolmaster-emulator: {}: {e}", cli.units.display());
            return ExitCode::from(2);
        }
    };

    let ambient_c = cli.ambient.unwrap_or(cfg.ambient_c);
    let step_interval_ms = cli.step_interval_ms.unwrap_or(cfg.step_interval_ms);
    let step_c = cli.step_c.unwrap_or(cfg.step_c);
    let unit_count = cfg.units.len();

    let emulator = match FakeCoolmaster::start_on(cli.listen, cfg.units, cli.connection_cap).await {
        Ok(emu) => emu,
        Err(e) => {
            eprintln!("coolmaster-emulator: could not bind {}: {e}", cli.listen);
            return ExitCode::from(1);
        }
    };

    let mut last_control = ControlConfig { down: cli.down, ..ControlConfig::default() };
    if cli.down {
        emulator.set_up(false);
    }
    if let Some(ref control_path) = cli.control {
        match read_control_file(control_path, cli.down) {
            Ok(ctrl) => {
                emulator.apply_control(&ctrl);
                last_control = ctrl;
            }
            Err(e) => eprintln!("coolmaster-emulator: warning: {e}"),
        }
    }

    println!("listening on {} ({unit_count} units, ambient {ambient_c:.1}C, cap {})", emulator.address, cli.connection_cap);
    let _ = std::io::stdout().flush();

    let mut temp_tick = tokio::time::interval(Duration::from_millis(step_interval_ms));
    temp_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // First tick fires immediately; skip it so initial readings stand for one full interval.
    // WAIT: emulator-shutdown
    temp_tick.tick().await;

    let mut control_tick = tokio::time::interval(CONTROL_POLL_INTERVAL);
    control_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // WAIT: emulator-shutdown
    control_tick.tick().await;

    let mut sigterm = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("coolmaster-emulator: failed to register SIGTERM handler: {e}");
            return ExitCode::from(1);
        }
    };

    loop {
        // WAIT: emulator-shutdown
        tokio::select! {
            _ = temp_tick.tick() => {
                emulator.step_temperatures(ambient_c, step_c);
            }
            _ = control_tick.tick(), if cli.control.is_some() => {
                if let Some(ref control_path) = cli.control {
                    match read_control_file(control_path, cli.down) {
                        Ok(ctrl) if ctrl != last_control => {
                            emulator.apply_control(&ctrl);
                            last_control = ctrl;
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!("coolmaster-emulator: warning: {e}"),
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            _ = sigterm.recv() => {
                break;
            }
        }
    }

    ExitCode::SUCCESS
}
