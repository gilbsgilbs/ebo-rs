#![warn(clippy::pedantic)]

//! `ebo` — a standalone Enabot EBO SE controller.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use ebo_rs::config::Config;
use ebo_rs::ebo::discover;
use ebo_rs::robot::{Action, Command, Event, Robot};
use ebo_rs::tutk::av::Media;

#[derive(Debug, Parser)]
#[command(
    name = "ebo",
    version,
    about = "Phone-free, cloud-free Enabot EBO SE control"
)]
struct Cli {
    /// TOML configuration file.
    #[arg(long, global = true, env = "EBO_CONFIG")]
    config: Option<PathBuf>,

    /// .env file to read credentials from.
    #[arg(long, global = true)]
    env_file: Option<PathBuf>,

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
        /// Enabot numeric user id to include in the request.
        #[arg(long)]
        user_id: Option<String>,
        /// Write the discovered credentials to this TOML file.
        #[arg(long)]
        save: Option<PathBuf>,
        /// Seconds to wait for the UDP announcement.
        #[arg(long, default_value_t = 30)]
        wait: u64,
    },

    /// Connect and print a battery/status report.
    Status,

    /// Drive the robot for a short pulse.
    Move {
        direction: Direction,
        /// Speed in [0, 1].
        #[arg(long, default_value_t = 1.0)]
        speed: f32,
        #[arg(long, default_value_t = 400)]
        duration_ms: u64,
    },

    /// Execute a named action (dock, undock, eyes-on, night-off, ...).
    Action { name: String },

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

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Direction {
    Forward,
    Back,
    Left,
    Right,
    Stop,
}

/// Interactive commands accepted by `ebo stream` on stdin.
#[derive(Debug, clap::Subcommand)]
enum StreamCmd {
    /// Drive with a forward/turn pair for a short pulse.
    Move {
        forward: f32,
        #[arg(default_value_t = 0.0)]
        turn: f32,
        #[arg(default_value_t = 300)]
        duration_ms: u64,
    },
    /// Execute a named action.
    Action { name: String },
    /// Stop immediately.
    Stop,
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
    match cli.command {
        Cmd::Discover {
            ip,
            user_id,
            save,
            wait,
        } => {
            discover_cmd(
                cli.config.as_deref(),
                cli.env_file.as_deref(),
                ip,
                user_id,
                save,
                wait,
            )
            .await
        }
        Cmd::Status => status_cmd(cli.config.as_deref(), cli.env_file.as_deref()).await,
        Cmd::Move {
            direction,
            speed,
            duration_ms,
        } => {
            move_cmd(
                cli.config.as_deref(),
                cli.env_file.as_deref(),
                direction,
                speed,
                duration_ms,
            )
            .await
        }
        Cmd::Action { name } => {
            action_cmd(cli.config.as_deref(), cli.env_file.as_deref(), &name).await
        }
        Cmd::Stream { audio_out, quiet } => {
            stream_cmd(
                cli.config.as_deref(),
                cli.env_file.as_deref(),
                audio_out,
                quiet,
            )
            .await
        }
        Cmd::RawMavlink { hex } => {
            let bytes = hex::decode(hex.trim()).context("hex decode")?;
            run_one_command(
                cli.config.as_deref(),
                cli.env_file.as_deref(),
                Command::RawMavlink(bytes),
            )
            .await
        }
    }
}

async fn discover_cmd(
    config: Option<&std::path::Path>,
    env_file: Option<&std::path::Path>,
    ip: Option<Ipv4Addr>,
    user_id: Option<String>,
    save: Option<PathBuf>,
    wait: u64,
) -> Result<()> {
    let partial = Config::load_partial(config, env_file)?;
    let ip = match ip.or(partial.robot_ip) {
        Some(ip) => ip,
        None => discover::wait_for_announcement(Duration::from_secs(wait)).await?,
    };
    let user_id = user_id
        .or(partial.user_id.clone())
        .unwrap_or_else(|| "0".to_string());
    let d = discover::query_uid(ip, &user_id).await?;
    let identity = if d.token_id.is_empty() {
        user_id.clone()
    } else {
        d.token_id.clone()
    };
    println!("robot    : {}", d.ip);
    println!("uid      : {}", d.uid);
    println!("token    : {} chars", d.token.len());
    println!(
        "token id : {}",
        if d.token_id.is_empty() {
            "(none)"
        } else {
            &d.token_id
        }
    );
    println!("account  : {identity}");
    println!("privilege: {}", d.privilege);

    if let Some(path) = save {
        let cfg = Config {
            uid: d.uid,
            token: d.token,
            identity,
            auth_key: partial.auth_key,
            psk_identity_prefix: partial.psk_identity_prefix,
            robot_ip: Some(d.ip),
            robot_port: partial.robot_port,
            user_id: Some(user_id),
            start_token: partial.start_token,
            start_token_blob: partial.start_token_blob,
        };
        cfg.save(&path)?;
        eprintln!("wrote {}", path.display());
    }
    Ok(())
}

async fn connect(
    config: Option<&std::path::Path>,
    env_file: Option<&std::path::Path>,
) -> Result<(Robot, mpsc::Sender<Command>)> {
    let cfg = Config::load(config, env_file)?;
    tracing::info!("connecting: {}", cfg.summary());
    Robot::connect(&cfg).await
}

async fn status_cmd(
    config: Option<&std::path::Path>,
    env_file: Option<&std::path::Path>,
) -> Result<()> {
    let (mut robot, _cmd) = connect(config, env_file).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            println!("connected (no battery report within 10s)");
            return Ok(());
        }
        match tokio::time::timeout(left, robot.next_event()).await {
            Ok(Ok(Event::Battery(b))) => {
                println!("battery: {}% charge={}", b.percent, b.charge);
                return Ok(());
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                println!("connected (no battery report within 10s)");
                return Ok(());
            }
        }
    }
}

async fn move_cmd(
    config: Option<&std::path::Path>,
    env_file: Option<&std::path::Path>,
    direction: Direction,
    speed: f32,
    duration_ms: u64,
) -> Result<()> {
    let speed = speed.clamp(0.0, 1.0);
    let cmd = match direction {
        Direction::Forward => Command::Move {
            forward: speed,
            turn: 0.0,
            duration_ms,
        },
        Direction::Back => Command::Move {
            forward: -speed,
            turn: 0.0,
            duration_ms,
        },
        Direction::Left => Command::Move {
            forward: 0.0,
            turn: -speed,
            duration_ms,
        },
        Direction::Right => Command::Move {
            forward: 0.0,
            turn: speed,
            duration_ms,
        },
        Direction::Stop => Command::Stop,
    };
    run_one_command(config, env_file, cmd).await
}

async fn action_cmd(
    config: Option<&std::path::Path>,
    env_file: Option<&std::path::Path>,
    name: &str,
) -> Result<()> {
    let action = Action::parse(name).with_context(|| format!("unknown action `{name}`"))?;
    run_one_command(config, env_file, Command::Action(action)).await
}

async fn run_one_command(
    config: Option<&std::path::Path>,
    env_file: Option<&std::path::Path>,
    cmd: Command,
) -> Result<()> {
    let (mut robot, tx) = connect(config, env_file).await?;
    tx.send(cmd).await.context("send command")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            bail!("command was not acknowledged in time");
        }
        match tokio::time::timeout(left, robot.next_event()).await {
            Ok(Ok(Event::CommandDone | Event::Quit)) => return Ok(()),
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => bail!("command was not acknowledged in time"),
        }
    }
}

async fn stream_cmd(
    config: Option<&std::path::Path>,
    env_file: Option<&std::path::Path>,
    audio_out: Option<PathBuf>,
    quiet: bool,
) -> Result<()> {
    let (mut robot, cmd_tx) = connect(config, env_file).await?;

    // stdin -> command channel
    let stdin_tx = cmd_tx.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            match parse_control_line(&line) {
                Ok(Command::Quit) => {
                    let _ = stdin_tx.send(Command::Quit).await;
                    break;
                }
                Ok(cmd) => {
                    let _ = stdin_tx.send(cmd).await;
                }
                Err(err) => {
                    eprintln!("{err}");
                    eprintln!("commands: move <forward> <turn> [ms] | action <name> | stop | quit");
                }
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
                Event::Battery(b) => tracing::info!("battery {}% charge={}", b.percent, b.charge),
                Event::Quit => break,
                Event::CommandDone => {}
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
            forward: forward.clamp(-1.0, 1.0),
            turn: turn.clamp(-1.0, 1.0),
            duration_ms,
        },
        StreamCmd::Action { name } => {
            let action = Action::parse(&name).ok_or_else(|| {
                clap::Error::raw(
                    clap::error::ErrorKind::InvalidValue,
                    format!("unknown action `{name}`"),
                )
            })?;
            Command::Action(action)
        }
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
}
