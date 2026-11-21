//! `ebo` — a standalone Enabot EBO SE controller.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::builder::TypedValueParser;
use clap::{Parser, Subcommand, ValueEnum};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use ebo_rs::config::Config;
use ebo_rs::ebo::discover;
use ebo_rs::ebo::mavlink::Status;
use ebo_rs::robot::{Action, Command, Event, Robot};
use ebo_rs::tutk::av::Media;

#[derive(Debug, Parser)]
#[command(
    name = "ebo",
    version,
    about = "Phone-free, cloud-free Enabot EBO SE control"
)]
struct Cli {
    /// TOML configuration file. Defaults to `ebo.toml` in the current directory.
    #[arg(long, global = true, env = "EBO_CONFIG")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Find the robot on the LAN and read its TUTK credentials over TCP 9990.
    Discover {
        /// Robot IPv4 address. If omitted, listen for the robot's UDP 9989
        /// announcement (put the robot in pairing mode).
        #[arg(long)]
        ip: Option<Ipv4Addr>,
        /// Enabot numeric user id to include in the request. Required unless
        /// `user_id` is set in the configuration file.
        #[arg(long)]
        user_id: Option<String>,
        /// Write the discovered credentials to this TOML file.
        #[arg(long)]
        save: Option<PathBuf>,
        /// Overwrite the file named by `--save` if it already exists.
        #[arg(long)]
        force: bool,
        /// Seconds to wait for the UDP announcement.
        #[arg(long, default_value_t = 30)]
        wait: u64,
    },

    /// Connect and print a battery/status report.
    Status,

    /// Drive the robot for a short pulse.
    Move {
        direction: Direction,
        /// Speed, from 0 to 1.
        #[arg(long, default_value_t = 1.0, value_parser = speed_parser)]
        speed: f32,
        #[arg(long, default_value_t = 400)]
        duration_ms: u64,
    },

    /// Execute a named action.
    Action {
        #[arg(value_parser = action_parser())]
        action: Action,
    },

    /// Stream raw H.265 video (Annex-B) to stdout and accept commands on stdin.
    Stream {
        /// Write raw audio frames to this file.
        #[arg(long)]
        audio_out: Option<PathBuf>,
        /// Do not print stream statistics to stderr.
        #[arg(long)]
        quiet: bool,
    },

    /// Send a raw `MAVLink` frame (hex) over the `RDT` control channel.
    #[command(about = "Send a raw MAVLink frame (hex) over the RDT control channel")]
    RawMavlink { hex: String },
}

/// Accept only the actions that exist, and list them in `--help`.
fn action_parser() -> impl TypedValueParser<Value = Action> {
    clap::builder::PossibleValuesParser::new(Action::names()).try_map(|name| name.parse::<Action>())
}

/// Parse a speed in `0.0..=1.0`.
fn speed_parser(value: &str) -> std::result::Result<f32, String> {
    parse_in_range(value, 0.0, 1.0)
}

/// Parse a motor axis in `-1.0..=1.0`.
fn axis_parser(value: &str) -> std::result::Result<f32, String> {
    parse_in_range(value, -1.0, 1.0)
}

fn parse_in_range(value: &str, min: f32, max: f32) -> std::result::Result<f32, String> {
    let parsed: f32 = value
        .parse()
        .map_err(|_| format!("`{value}` is not a number"))?;
    if (min..=max).contains(&parsed) {
        Ok(parsed)
    } else {
        Err(format!("`{value}` is not in {min}..={max}"))
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Direction {
    Forward,
    Back,
    Left,
    Right,
    Stop,
}

impl Direction {
    fn command(self, speed: f32, duration_ms: u64) -> Command {
        let (forward, turn) = match self {
            Self::Forward => (speed, 0.0),
            Self::Back => (-speed, 0.0),
            Self::Left => (0.0, -speed),
            Self::Right => (0.0, speed),
            Self::Stop => return Command::Stop,
        };
        Command::Move {
            forward,
            turn,
            duration_ms,
        }
    }
}

/// What to do once the robot is connected.
enum Task {
    Status,
    Run(Command),
    Stream {
        audio_out: Option<PathBuf>,
        quiet: bool,
    },
}

/// Interactive commands accepted by `ebo stream` on stdin.
#[derive(Debug, clap::Subcommand)]
enum StreamCmd {
    /// Drive with a forward/turn pair for a short pulse.
    ///
    /// Without `allow_negative_numbers`, clap reads `-0.5` as a flag.
    #[command(allow_negative_numbers = true)]
    Move {
        #[arg(value_parser = axis_parser)]
        forward: f32,
        #[arg(default_value_t = 0.0, value_parser = axis_parser)]
        turn: f32,
        #[arg(default_value_t = 300)]
        duration_ms: u64,
    },
    /// Execute a named action.
    Action {
        #[arg(value_parser = action_parser())]
        action: Action,
    },
    /// Stop immediately.
    Stop,
    /// Send a raw `MAVLink` frame (hex) over the control channel.
    Raw { hex: String },
    /// End the stream.
    Quit,
}

#[derive(Debug, clap::Parser)]
#[command(no_binary_name = true)]
struct StreamCommandLine {
    #[command(subcommand)]
    command: StreamCmd,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let config_path = cli.config.clone();
    let config_path = config_path.as_deref();

    // `discover` is the one command that runs without credentials, since it is
    // how credentials are obtained.
    let task = match cli.command {
        Cmd::Discover {
            ip,
            user_id,
            save,
            force,
            wait,
        } => {
            let cfg = Config::load_partial(config_path)?;
            return discover_cmd(cfg, ip, user_id, save, force, wait).await;
        }
        Cmd::Status => Task::Status,
        Cmd::Move {
            direction,
            speed,
            duration_ms,
        } => Task::Run(direction.command(speed, duration_ms)),
        Cmd::Action { action } => Task::Run(Command::Action(action)),
        Cmd::Stream { audio_out, quiet } => Task::Stream { audio_out, quiet },
        Cmd::RawMavlink { hex } => Task::Run(Command::RawMavlink(
            hex::decode(hex.trim()).context("hex decode")?,
        )),
    };

    let cfg = Config::load(config_path)?;
    tracing::info!("connecting: {}", cfg.summary());
    let (mut robot, commands) = Robot::connect(&cfg).await?;

    let result = match task {
        Task::Status => status_cmd(&mut robot).await,
        Task::Run(cmd) => run_one_command(&mut robot, &commands, cmd).await,
        Task::Stream { audio_out, quiet } => {
            stream_cmd(&mut robot, &commands, audio_out, quiet).await
        }
    };

    // Release the robot's session even when the command failed: it serves one
    // at a time, and a session it still believes is live costs the next run its
    // video.
    if let Err(error) = robot.shutdown().await {
        tracing::warn!(%error, "could not release the robot session cleanly");
    }
    result
}

async fn discover_cmd(
    cfg: Config,
    ip: Option<Ipv4Addr>,
    user_id: Option<String>,
    save: Option<PathBuf>,
    force: bool,
    wait: u64,
) -> Result<()> {
    let user_id = user_id
        .or_else(|| cfg.user_id.clone())
        .context("--user-id is required (or set `user_id` in the configuration file)")?;
    let ip = match ip.or(cfg.robot_ip) {
        Some(ip) => ip,
        None => discover::wait_for_announcement(Duration::from_secs(wait)).await?,
    };

    let found = discover::query_uid(ip, &user_id).await?;
    let report = found.report;
    let identity = if report.token_id.is_empty() {
        user_id.clone()
    } else {
        report.token_id.clone()
    };
    println!("robot    : {}", found.ip);
    println!("uid      : {}", report.uid);
    println!("token    : {} chars", report.token.len());
    println!(
        "token id : {}",
        if report.token_id.is_empty() {
            "(none)"
        } else {
            &report.token_id
        }
    );
    println!("account  : {identity}");
    println!("privilege: {}", report.privilege);

    if let Some(path) = save {
        // Keep every other setting the config file already had.
        let cfg = Config {
            uid: report.uid,
            token: report.token,
            identity,
            robot_ip: Some(found.ip),
            user_id: Some(user_id),
            ..cfg
        };
        cfg.save(&path, force)?;
        eprintln!("wrote {}", path.display());
    }
    Ok(())
}

/// How long to wait for a status report or a command acknowledgement.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// Pump the event loop until `want` accepts an event, or the timeout expires.
async fn wait_for<T>(
    robot: &mut Robot,
    timeout: Duration,
    mut want: impl FnMut(&Event) -> Option<T>,
) -> Result<T> {
    tokio::time::timeout(timeout, async {
        loop {
            let event = robot.next_event().await?;
            if let Some(value) = want(&event) {
                return Ok(value);
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out after {timeout:?}"))?
}

async fn status_cmd(robot: &mut Robot) -> Result<()> {
    // `status` exists to report the status, so having none is a failure, not a
    // success with a consoling message.
    let battery = wait_for(robot, REPLY_TIMEOUT, |event| match event {
        Event::Status(Status::Battery(battery)) => Some(*battery),
        _ => None,
    })
    .await
    .context("connected, but the robot sent no battery report")?;
    println!(
        "battery: {}% charge={} {:.2}V",
        battery.percent, battery.charge, battery.volts
    );
    Ok(())
}

async fn run_one_command(
    robot: &mut Robot,
    commands: &mpsc::Sender<Command>,
    cmd: Command,
) -> Result<()> {
    commands.send(cmd).await.context("send command")?;
    let acknowledged = wait_for(robot, REPLY_TIMEOUT, |event| match event {
        Event::CommandDone { acknowledged } => Some(*acknowledged),
        Event::Quit => Some(false),
        _ => None,
    })
    .await
    .context("no reply to the command")?;
    anyhow::ensure!(
        acknowledged,
        "the robot did not acknowledge the command, so it had no effect"
    );
    Ok(())
}

async fn stream_cmd(
    robot: &mut Robot,
    commands: &mpsc::Sender<Command>,
    audio_out: Option<PathBuf>,
    quiet: bool,
) -> Result<()> {
    // stdin -> command channel
    let stdin_tx = commands.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        loop {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                Ok(None) => break, // stdin closed
                Err(error) => {
                    tracing::warn!(%error, "stdin read failed; no more commands will be read");
                    break;
                }
            };
            let cmd = match parse_control_line(&line) {
                Ok(cmd) => cmd,
                Err(err) => {
                    eprintln!("{err}");
                    eprintln!("commands: move <forward> <turn> [ms] | action <name> | stop | quit");
                    continue;
                }
            };
            let last = matches!(cmd, Command::Quit);
            // A closed channel means the event loop is gone, so further
            // commands would vanish without a word.
            if stdin_tx.send(cmd).await.is_err() || last {
                break;
            }
        }
    });

    let mut stdout = tokio::io::stdout();
    let mut audio = match audio_out {
        Some(path) => Some(tokio::fs::File::create(&path).await?),
        None => None,
    };
    let mut video_frames = 0u64;
    let mut audio_frames = 0u64;
    let mut last_stats = tokio::time::Instant::now();

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            event = robot.next_event() => match event? {
                Event::Media(Media::Video { data, codec, keyframe }) => {
                    if video_frames == 0 {
                        tracing::info!("video codec: {}{}", ebo_rs::tutk::av::codec_name(codec), if keyframe { " (keyframe)" } else { "" });
                    }
                    stdout.write_all(&data).await?;
                    stdout.flush().await?;
                    video_frames += 1;
                }
                Event::Media(Media::Audio { data, codec, flags }) => {
                    if audio_frames == 0 {
                        tracing::info!("audio codec: {}", ebo_rs::tutk::av::audio_codec_name(codec));
                    }
                    audio_frames += 1;
                    if let Some(f) = audio.as_mut() {
                        f.write_all(&[codec, flags]).await?;
                        f.write_all(&u16::try_from(data.len())?.to_le_bytes()).await?;
                        f.write_all(&data).await?;
                    }
                }
                Event::Status(Status::Battery(b)) => tracing::info!("battery {}% charge={} {:.2}V", b.percent, b.charge, b.volts),
                Event::Status(Status::Param { id, value }) => tracing::info!("{id} = {value}"),
                Event::Quit => break,
                Event::CommandDone { acknowledged } => {
                    if !acknowledged {
                        tracing::warn!("the robot did not acknowledge the command");
                    }
                }
            }
        }
        if !quiet && last_stats.elapsed() >= Duration::from_secs(5) {
            last_stats = tokio::time::Instant::now();
            eprintln!("video={video_frames} audio={audio_frames} frames");
        }
    }
    stdout.flush().await?;
    Ok(())
}

fn parse_control_line(line: &str) -> std::result::Result<Command, clap::Error> {
    let parsed = StreamCommandLine::try_parse_from(line.split_whitespace())?;
    Ok(match parsed.command {
        StreamCmd::Quit => Command::Quit,
        StreamCmd::Stop => Command::Stop,
        StreamCmd::Move {
            forward,
            turn,
            duration_ms,
        } => Command::Move {
            forward,
            turn,
            duration_ms,
        },
        StreamCmd::Action { action } => Command::Action(action),
        StreamCmd::Raw { hex } => Command::RawMavlink(hex::decode(hex.trim()).map_err(|e| {
            clap::Error::raw(clap::error::ErrorKind::InvalidValue, format!("{e}\n"))
        })?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_command_grammar() {
        match parse_control_line("move 0.5 0.25 400").expect("move") {
            Command::Move {
                forward,
                turn,
                duration_ms,
            } => {
                assert!((forward - 0.5).abs() < f32::EPSILON);
                assert!((turn - 0.25).abs() < f32::EPSILON);
                assert_eq!(duration_ms, 400);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(matches!(
            parse_control_line("action dock").expect("action"),
            Command::Action(Action::Dock)
        ));
        assert!(matches!(
            parse_control_line("stop").expect("stop"),
            Command::Stop
        ));
        assert!(matches!(
            parse_control_line("quit").expect("quit"),
            Command::Quit
        ));
        assert!(parse_control_line("warp 9").is_err());
        assert!(parse_control_line("action not-an-action").is_err());
    }

    /// Out-of-range input is rejected, not quietly clamped to the limit.
    #[test]
    fn out_of_range_axes_are_rejected() {
        assert!(parse_control_line("move 2").is_err());
        assert!(parse_control_line("move 0.5 -3").is_err());
        assert!(parse_control_line("move nonsense").is_err());
        assert!(parse_control_line("move 1 -1").is_ok());
        assert!(matches!(
            parse_control_line("move -0.5 -0.25 200").expect("negative move"),
            Command::Move { forward, turn, duration_ms }
                if (forward + 0.5).abs() < f32::EPSILON
                    && (turn + 0.25).abs() < f32::EPSILON
                    && duration_ms == 200
        ));
        assert_eq!(speed_parser("0.5"), Ok(0.5));
        assert!(speed_parser("-0.1").is_err());
        assert!(speed_parser("1.1").is_err());
        assert!(axis_parser("-1").is_ok());
    }

    /// The error clap shows for a bad action has to name the valid ones.
    #[test]
    fn action_errors_list_the_choices() {
        let err = parse_control_line("action fly").unwrap_err().to_string();
        assert!(err.contains("eyes-on"), "{err}");
    }

    #[test]
    fn direction_maps_to_motor_axes() {
        assert!(matches!(
            Direction::Forward.command(0.5, 100),
            Command::Move { forward, turn, duration_ms }
                if (forward - 0.5).abs() < f32::EPSILON && turn == 0.0 && duration_ms == 100
        ));
        assert!(matches!(
            Direction::Back.command(0.5, 100),
            Command::Move { forward, .. } if (forward + 0.5).abs() < f32::EPSILON
        ));
        assert!(matches!(
            Direction::Left.command(0.5, 100),
            Command::Move { turn, .. } if (turn + 0.5).abs() < f32::EPSILON
        ));
        assert!(matches!(
            Direction::Right.command(0.5, 100),
            Command::Move { turn, .. } if (turn - 0.5).abs() < f32::EPSILON
        ));
        assert!(matches!(Direction::Stop.command(1.0, 100), Command::Stop));
    }
}
