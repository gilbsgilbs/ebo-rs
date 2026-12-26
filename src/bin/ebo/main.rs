//! `ebo` — a standalone Enabot EBO SE controller.

mod cli;
mod commands;
mod stream;
mod video;
mod wifi;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;

use ebo_rs::config::Config;
use ebo_rs::ebo::mavlink;
use ebo_rs::robot::{Command, Robot};

use crate::cli::{Cli, Cmd, CodecCmd, Direction, QualityCmd, SpeedCmd, VolumeCmd, parse_io_type};
use crate::commands::{
    codec_cmd, discover_cmd, ioctl_cmd, param_cmd, quality_cmd, run_one_command, status_cmd,
};
use crate::stream::{relay_sound, stream_cmd};
use crate::video::{snapshot_cmd, stats_cmd};
use crate::wifi::{terminal_code, wifi_code, write_png};

/// What to do once the robot is connected.
enum Task {
    Status,
    Run(Command),
    /// Drive, with the speed resolved against the configuration file.
    Move {
        direction: Direction,
        speed: Option<f32>,
        duration_ms: u64,
    },
    /// Write one of the named parameters the CLI exposes.
    Param {
        group: &'static str,
        key: &'static str,
        value: f32,
    },
    Stream {
        audio_out: Option<PathBuf>,
        audio_in: Option<PathBuf>,
        quiet: bool,
        no_audio: bool,
    },
    Quality {
        command: QualityCmd,
    },
    Codec {
        command: CodecCmd,
    },
    Snapshot {
        out: PathBuf,
        jpeg: bool,
        timeout: u64,
    },
    Stats {
        seconds: u64,
    },
    Ioctl {
        io_type: Option<u32>,
        payload: Vec<u8>,
        listen: Option<u64>,
        wait: Option<u32>,
        timeout: u64,
    },
}

/// Turn a parsed command into the task to run once connected.
fn task_from(command: Cmd) -> Result<Task> {
    Ok(match command {
        Cmd::Discover { .. } => unreachable!("handled before the connection"),
        Cmd::Status => Task::Status,
        Cmd::Move {
            direction,
            speed,
            duration_ms,
        } => Task::Move {
            direction,
            speed,
            duration_ms,
        },
        Cmd::Speed {
            command: SpeedCmd::Set { level },
        } => Task::Param {
            group: "control",
            key: "speed",
            value: level,
        },
        Cmd::Volume {
            command: VolumeCmd::Set { level },
        } => Task::Param {
            group: "audio",
            key: "call_volume",
            value: level,
        },
        Cmd::Action { action } => Task::Run(Command::Action(action)),
        Cmd::Play { sound } => Task::Run(Command::Play(
            std::fs::read(&sound).with_context(|| format!("read {}", sound.display()))?,
        )),
        Cmd::Wifi { ssid, png } => {
            let password = rpassword::prompt_password("Wi-Fi password: ")?;
            let code = wifi_code(&ssid, &password)?;
            if let Some(path) = png {
                write_png(&code, &path)?;
                println!("Wrote {}", path.display());
            } else {
                println!("{}", terminal_code(&code));
            }
            println!("Press Enter to make the robot scan it. It leaves its current network.");
            std::io::stdin().read_line(&mut String::new())?;
            println!("Once both its lights are on, hold the code about 15 cm from the camera.");
            Task::Run(Command::RawMavlink(mavlink::change_wifi_frame()))
        }
        Cmd::Stream {
            audio_out,
            audio_in,
            quiet,
            no_audio,
        } => Task::Stream {
            audio_out,
            audio_in,
            quiet,
            no_audio,
        },
        Cmd::RawMavlink { hex } => Task::Run(Command::RawMavlink(
            hex::decode(hex.trim()).context("hex decode")?,
        )),
        Cmd::Quality { command } => Task::Quality { command },
        Cmd::Codec { command } => Task::Codec { command },
        Cmd::Snapshot { out, jpeg, timeout } => Task::Snapshot { out, jpeg, timeout },
        Cmd::Stats { seconds } => Task::Stats { seconds },
        Cmd::Ioctl {
            io_type,
            payload,
            listen,
            wait,
            timeout,
        } => Task::Ioctl {
            io_type: io_type.as_deref().map(parse_io_type).transpose()?,
            payload: match payload {
                Some(hex) => hex::decode(hex.trim()).context("hex decode")?,
                None => vec![0u8; 8],
            },
            listen,
            wait: wait.as_deref().map(parse_io_type).transpose()?,
            timeout,
        },
    })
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
        command => task_from(command)?,
    };

    let cfg = Config::load(config_path)?;
    tracing::info!("connecting: {}", cfg.summary());
    let (mut robot, commands) = Robot::connect(&cfg).await?;
    commands.send(Command::Video(true)).await?;

    let result = match task {
        Task::Status => status_cmd(&mut robot).await,
        Task::Run(cmd) => run_one_command(&mut robot, &commands, cmd).await,
        Task::Move {
            direction,
            speed,
            duration_ms,
        } => {
            let command = direction.command(speed.unwrap_or(cfg.speed), duration_ms);
            run_one_command(&mut robot, &commands, command).await
        }
        Task::Param { group, key, value } => {
            param_cmd(&mut robot, &commands, group, key, value).await
        }
        Task::Stream {
            audio_out,
            audio_in,
            quiet,
            no_audio,
        } => {
            if let Some(path) = audio_in {
                tokio::spawn(relay_sound(path, commands.clone()));
            }
            if no_audio {
                commands.send(Command::Audio(false)).await?;
            }
            stream_cmd(&mut robot, &commands, audio_out, quiet).await
        }
        Task::Quality { command } => quality_cmd(&mut robot, command).await,
        Task::Codec { command } => codec_cmd(&mut robot, command).await,
        Task::Snapshot { out, jpeg, timeout } => {
            snapshot_cmd(&mut robot, &out, jpeg, timeout).await
        }
        Task::Stats { seconds } => stats_cmd(&mut robot, seconds).await,
        Task::Ioctl {
            io_type,
            payload,
            listen,
            wait,
            timeout,
        } => ioctl_cmd(&mut robot, io_type, &payload, listen, wait, timeout).await,
    };

    // Release the robot's session even when the command failed: it serves one
    // at a time, and a session it still believes is live costs the next run its
    // video.
    if let Err(error) = robot.shutdown().await {
        tracing::warn!(%error, "could not release the robot session cleanly");
    }
    result
}
