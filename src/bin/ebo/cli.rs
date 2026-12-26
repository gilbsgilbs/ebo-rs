//! The command line.

use std::net::Ipv4Addr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::builder::TypedValueParser;
use clap::{Parser, Subcommand, ValueEnum};

use ebo_rs::quality::Level;
use ebo_rs::robot::{Action, Command};

#[derive(Debug, Parser)]
#[command(
    name = "ebo",
    version,
    about = "Phone-free, cloud-free Enabot EBO SE control"
)]
pub struct Cli {
    /// TOML configuration file. Defaults to `ebo.toml` in the current directory.
    #[arg(long, global = true, env = "EBO_CONFIG")]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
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
        /// Speed, from 0 to 1. Defaults to `speed` in the configuration file.
        #[arg(long, value_parser = speed_parser)]
        speed: Option<f32>,
        #[arg(long, default_value_t = 400)]
        duration_ms: u64,
    },

    /// Write the robot's stored speed level.
    Speed {
        #[command(subcommand)]
        command: SpeedCmd,
    },

    /// Write the robot's speaker volume.
    Volume {
        #[command(subcommand)]
        command: VolumeCmd,
    },

    /// Execute a named action.
    Action {
        #[arg(value_parser = action_parser())]
        action: Action,
    },

    /// Stream raw H.265 video (Annex-B) to stdout and accept commands on stdin.
    Stream {
        /// Write the sound to this file, as headerless G.711 A-law, 8 kHz mono.
        #[arg(long)]
        audio_out: Option<PathBuf>,
        /// Play the live sound written to this pipe on the robot's speaker, in the
        /// same format. Sound more than 0.4 seconds late is skipped.
        #[arg(long)]
        audio_in: Option<PathBuf>,
        /// Do not print stream statistics to stderr.
        #[arg(long)]
        quiet: bool,
        /// Stop the robot's audio feed as soon as the session is up.
        #[arg(long)]
        no_audio: bool,
    },

    /// Play a sound file on the robot's speaker.
    Play {
        /// Headerless G.711 A-law, 8 kHz mono.
        sound: PathBuf,
    },

    /// Move the robot to another Wi-Fi network, with a QR code it scans.
    Wifi {
        /// Name of the network.
        ssid: String,
        /// Write the code to this PNG file, to show it on a phone. It holds the
        /// password.
        #[arg(long)]
        png: Option<PathBuf>,
    },

    /// Send a raw `MAVLink` frame (hex) over the `RDT` control channel.
    #[command(about = "Send a raw MAVLink frame (hex) over the RDT control channel")]
    RawMavlink { hex: String },

    /// Read or set the video quality the robot sends.
    Quality {
        #[command(subcommand)]
        command: QualityCmd,
    },

    /// Read or set which encoder the robot uses.
    Codec {
        #[command(subcommand)]
        command: CodecCmd,
    },

    /// Save one still image from the camera.
    Snapshot {
        /// Where to write the raw keyframe.
        #[arg(long, default_value = "snapshot.h265")]
        out: PathBuf,
        /// Also write a JPEG beside it, using `ffmpeg`.
        #[arg(long)]
        jpeg: bool,
        /// Seconds to wait for a keyframe.
        #[arg(long, default_value_t = 15)]
        timeout: u64,
    },

    /// Measure throughput, frame rate and loss for a few seconds.
    Stats {
        #[arg(long, default_value_t = 15)]
        seconds: u64,
    },

    /// Send a TUTK AV `IOCtrl` and print the robot's reply (diagnostic).
    #[command(about = "Send a TUTK AV IOCtrl and print the robot's reply")]
    Ioctl {
        /// `IOCtrl` type to send, in hex (e.g. 0x322). Omit with --listen.
        io_type: Option<String>,
        /// Request payload, in hex. Defaults to eight zero bytes.
        payload: Option<String>,
        /// Print every inbound `IOCtrl` for this many seconds and exit.
        #[arg(long)]
        listen: Option<u64>,
        /// Reply type to wait for, in hex. Defaults to the request type + 1.
        #[arg(long)]
        wait: Option<String>,
        /// Seconds to wait for the reply.
        #[arg(long, default_value_t = 5)]
        timeout: u64,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum SpeedCmd {
    /// Set the level the robot stores, 0 to 100.
    Set {
        #[arg(value_parser = level_parser)]
        level: f32,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum VolumeCmd {
    /// Set the speaker volume, 0 to 100.
    Set {
        #[arg(value_parser = level_parser)]
        level: f32,
    },
}

/// Parse a stored speed level in `0..=100`.
pub fn level_parser(value: &str) -> std::result::Result<f32, String> {
    parse_in_range(value, 0.0, 100.0)
}

#[derive(Debug, clap::Subcommand)]
pub enum CodecCmd {
    /// Print which encoder the robot is using.
    Get,
    /// Select the encoder. The robot keeps the choice across sessions.
    Set { codec: VideoCodec },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    /// The value the encoding `IOCtrl` carries, which is not the codec id the
    /// frame trailer reports.
    pub fn encode_type(self) -> i32 {
        match self {
            Self::H264 => 0,
            Self::H265 => 1,
        }
    }
}

#[derive(Debug, clap::Subcommand)]
pub enum QualityCmd {
    /// Print what the client asked for and what the robot is sending.
    Get,
    /// Set the level.
    Set { level: Level },
}

/// Parse a `0x`-prefixed or bare hexadecimal `IOCtrl` type.
pub fn parse_io_type(value: &str) -> Result<u32> {
    let text = value.trim();
    u32::from_str_radix(text.trim_start_matches("0x"), 16)
        .with_context(|| format!("`{text}` is not a hexadecimal IOCtrl type"))
}

/// Accept only the actions that exist, and list them in `--help`.
pub fn action_parser() -> impl TypedValueParser<Value = Action> {
    clap::builder::PossibleValuesParser::new(Action::names()).try_map(|name| name.parse::<Action>())
}

/// Parse a speed in `0.0..=1.0`.
fn speed_parser(value: &str) -> std::result::Result<f32, String> {
    parse_in_range(value, 0.0, 1.0)
}

/// Parse a motor axis in `-1.0..=1.0`.
pub fn axis_parser(value: &str) -> std::result::Result<f32, String> {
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
pub enum Direction {
    Forward,
    Back,
    Left,
    Right,
    Stop,
}

impl Direction {
    pub fn command(self, speed: f32, duration_ms: u64) -> Command {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsers_reject_values_out_of_range() {
        assert_eq!(speed_parser("0.5"), Ok(0.5));
        assert!(speed_parser("-0.1").is_err());
        assert!(speed_parser("1.1").is_err());
        assert!(axis_parser("-1").is_ok());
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
