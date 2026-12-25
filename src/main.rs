//! `ebo` — a standalone Enabot EBO SE controller.

use std::io::BufWriter;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use clap::builder::TypedValueParser;
use clap::{Parser, Subcommand, ValueEnum};
use image::{ImageFormat, Luma};
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::task::JoinHandle;

use ebo_rs::config::{Config, create_private};
use ebo_rs::ebo::discover;
use ebo_rs::ebo::mavlink::{self, ParamValue, Status};
use ebo_rs::quality::Level;
use ebo_rs::robot::{Action, Command, Event, PATROL_ACTIVE, Robot};
use ebo_rs::tutk::av::{
    Encoding, IOTYPE_ENCODING_GET, IOTYPE_ENCODING_GET_REPLY, IOTYPE_ENCODING_SET,
    IOTYPE_ENCODING_SET_REPLY, IOTYPE_QUALITY_GET, IOTYPE_QUALITY_GET_REPLY, IOTYPE_QUALITY_SET,
    IOTYPE_QUALITY_SET_REPLY, Media, Quality, StreamStats, codec_name, encoding_set_payload,
    quality_set_payload,
};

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
        /// Play this file or pipe on the robot's speaker as it is written, in the
        /// same format.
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
    Say {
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
enum SpeedCmd {
    /// Set the level the robot stores, 0 to 100.
    Set {
        #[arg(value_parser = level_parser)]
        level: f32,
    },
}

#[derive(Debug, clap::Subcommand)]
enum VolumeCmd {
    /// Set the speaker volume, 0 to 100.
    Set {
        #[arg(value_parser = level_parser)]
        level: f32,
    },
}

/// Parse a stored speed level in `0..=100`.
fn level_parser(value: &str) -> std::result::Result<f32, String> {
    parse_in_range(value, 0.0, 100.0)
}

#[derive(Debug, clap::Subcommand)]
enum CodecCmd {
    /// Print which encoder the robot is using.
    Get,
    /// Select the encoder. The robot keeps the choice across sessions.
    Set { codec: VideoCodec },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    /// The value the encoding `IOCtrl` carries, which is not the codec id the
    /// frame trailer reports.
    fn encode_type(self) -> i32 {
        match self {
            Self::H264 => 0,
            Self::H265 => 1,
        }
    }
}

#[derive(Debug, clap::Subcommand)]
enum QualityCmd {
    /// Print what the client asked for and what the robot is sending.
    Get,
    /// Set the level.
    Set { level: Level },
}

/// Parse a `0x`-prefixed or bare hexadecimal `IOCtrl` type.
fn parse_io_type(value: &str) -> Result<u32> {
    let text = value.trim();
    u32::from_str_radix(text.trim_start_matches("0x"), 16)
        .with_context(|| format!("`{text}` is not a hexadecimal IOCtrl type"))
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

/// The parameters `set` accepts, as `group-key`.
const LEVELS: [&str; 3] = ["control-speed", "audio-call_volume", "audio-volume"];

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
    /// Start or stop the robot's audio feed.
    Audio {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Write one of the robot's levels, 0 to 100.
    Set {
        #[arg(value_parser = LEVELS)]
        parameter: String,
        #[arg(value_parser = level_parser)]
        level: f32,
    },
    /// Ask for a parameter, which is then logged as `<parameter> = <value>`.
    Read { parameter: String },
    /// Set the video quality. `auto` lowers it while the video arrives late.
    Quality { level: Level },
    /// Start or stop the robot's video feed, keeping the session open.
    Video {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// End the stream.
    Quit,
}

#[derive(Debug, clap::Parser)]
#[command(no_binary_name = true)]
struct StreamCommandLine {
    #[command(subcommand)]
    command: StreamCmd,
}

/// The QR code that gives a paired robot another Wi-Fi network.
fn wifi_code(ssid: &str, password: &str) -> Result<QrCode> {
    QrCode::new(format!(
        "s={}&p={}&m=1",
        BASE64_STANDARD.encode(ssid),
        BASE64_STANDARD.encode(password)
    ))
    .map_err(anyhow::Error::msg)
}

/// Draw a code black on white, whatever the terminal's colours.
fn terminal_code(code: &QrCode) -> String {
    let lines: Vec<String> = code
        .render::<Dense1x2>()
        .build()
        .lines()
        .map(|line| format!("\x1b[30;107m{line}\x1b[0m"))
        .collect();
    lines.join("\n")
}

fn write_png(code: &QrCode, path: &Path) -> Result<()> {
    let file = create_private(path).with_context(|| format!("write {}", path.display()))?;
    code.render::<Luma<u8>>()
        .min_dimensions(800, 800)
        .build()
        .write_to(&mut BufWriter::new(file), ImageFormat::Png)?;
    Ok(())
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
        Cmd::Say { sound } => Task::Run(Command::Say(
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
/// How often `ebo stream` reports throughput.
const STATS_EVERY: Duration = Duration::from_secs(5);
/// How long a parameter write waits for the acknowledgement and the echo.
const PARAM_ECHO_WINDOW: Duration = Duration::from_secs(3);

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
    let playing = match &cmd {
        Command::Say(sound) => Duration::from_millis(sound.len() as u64 / 8),
        _ => Duration::ZERO,
    };
    commands.send(cmd).await.context("send command")?;
    let acknowledged = wait_for(robot, REPLY_TIMEOUT + playing, |event| match event {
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

/// Write a parameter and print the value the robot echoes back.
async fn param_cmd(
    robot: &mut Robot,
    commands: &mpsc::Sender<Command>,
    group: &str,
    key: &str,
    value: f32,
) -> Result<()> {
    let name = format!("{group}-{key}");
    commands
        .send(Command::SetParam {
            group: group.to_string(),
            key: key.to_string(),
            value: ParamValue::Number(value),
        })
        .await
        .context("send command")?;

    // The echo arrives in the same burst as the acknowledgement, so both are
    // collected in one pass rather than waited for in turn.
    let (mut acknowledged, mut echoed) = (false, None);
    pump(robot, PARAM_ECHO_WINDOW, |event| match event {
        Event::CommandDone { acknowledged: ack } => acknowledged = ack,
        Event::Status(Status::Param { id, value }) if id.starts_with(&name) => echoed = Some(value),
        _ => {}
    })
    .await?;

    anyhow::ensure!(
        acknowledged,
        "the robot did not acknowledge the write, so it had no effect"
    );
    match echoed {
        Some(value) => println!("{name} = {value}"),
        None => println!("{name} written, but the robot echoed no value back"),
    }
    Ok(())
}

/// Read or set the stream quality and print the robot's answer.
async fn quality_cmd(robot: &mut Robot, command: QualityCmd) -> Result<()> {
    let (io_type, payload, reply_type) = match command {
        QualityCmd::Get => (IOTYPE_QUALITY_GET, vec![0u8; 8], IOTYPE_QUALITY_GET_REPLY),
        QualityCmd::Set { level } => {
            let (channel, bitrate) = level.pair();
            (
                IOTYPE_QUALITY_SET,
                quality_set_payload(channel, bitrate).to_vec(),
                IOTYPE_QUALITY_SET_REPLY,
            )
        }
    };
    robot.send_io(io_type, &payload).await?;
    let data = wait_for(robot, REPLY_TIMEOUT, |event| match event {
        Event::IoCtrl { io_type, data } if *io_type == reply_type => Some(data.clone()),
        _ => None,
    })
    .await
    .context("the robot did not answer the quality request")?;
    let quality = Quality::decode(&data).context("the quality reply was too short")?;

    let named = |channel, bitrate| match Level::from_pair((channel, bitrate)) {
        Some(level) => format!("{level:?} (channel {channel}, {bitrate} kbit/s)").to_lowercase(),
        None => format!("channel {channel}, {bitrate} kbit/s"),
    };
    println!(
        "requested {}",
        named(quality.user_channel, quality.user_bitrate)
    );
    println!(
        "sending   {}",
        named(quality.ipc_channel, quality.ipc_bitrate)
    );
    println!(
        "result {}, fail_reasons {}{}",
        quality.result,
        quality.fail_reasons,
        if quality.switched() {
            ", the robot chose a different stream"
        } else {
            ""
        }
    );
    Ok(())
}

/// Read or set the encoder and print the robot's answer.
async fn codec_cmd(robot: &mut Robot, command: CodecCmd) -> Result<()> {
    let (io_type, payload, reply_type) = match command {
        CodecCmd::Get => (IOTYPE_ENCODING_GET, vec![0u8; 8], IOTYPE_ENCODING_GET_REPLY),
        CodecCmd::Set { codec } => (
            IOTYPE_ENCODING_SET,
            encoding_set_payload(codec.encode_type()).to_vec(),
            IOTYPE_ENCODING_SET_REPLY,
        ),
    };
    robot.send_io(io_type, &payload).await?;
    let data = wait_for(robot, REPLY_TIMEOUT, |event| match event {
        Event::IoCtrl { io_type, data } if *io_type == reply_type => Some(data.clone()),
        _ => None,
    })
    .await
    .context("the robot did not answer the encoding request")?;
    let encoding = Encoding::decode(&data).context("the encoding reply was too short")?;
    println!(
        "encoder {} (type {}), result {}",
        codec_name(encoding.codec()),
        encoding.encode_type,
        encoding.result
    );
    Ok(())
}

/// Wait for the first keyframe and write it out. A keyframe is a complete
/// IDR, so the file decodes on its own.
async fn snapshot_cmd(
    robot: &mut Robot,
    out: &std::path::Path,
    jpeg: bool,
    timeout: u64,
) -> Result<()> {
    let start = tokio::time::Instant::now();
    let (frame, codec) = wait_for(robot, Duration::from_secs(timeout), |event| match event {
        Event::Media(Media::Video {
            data,
            codec,
            keyframe: true,
            ..
        }) => Some((data.clone(), *codec)),
        _ => None,
    })
    .await
    .context("no keyframe arrived")?;
    std::fs::write(out, &frame).with_context(|| format!("write {}", out.display()))?;
    println!(
        "{} ({}, {} bytes, {:?})",
        out.display(),
        describe_video((codec, ebo_rs::sps::dimensions(codec, &frame))),
        frame.len(),
        start.elapsed()
    );
    if jpeg {
        // A bare keyframe has no container, so ffmpeg has to be told which
        // elementary stream it is; `ebo codec` decides that, not this command.
        let format = match codec {
            0x4e => "h264",
            0x50 => "hevc",
            other => anyhow::bail!("no ffmpeg format for codec {other:#04x}"),
        };
        let image = out.with_extension("jpg");
        let status = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", format, "-i"])
            .arg(out)
            .args(["-frames:v", "1", "-y"])
            .arg(&image)
            .status()
            .context("--jpeg needs ffmpeg on PATH")?;
        anyhow::ensure!(status.success(), "ffmpeg could not decode the keyframe");
        println!("{}", image.display());
    }
    Ok(())
}

/// Run the event loop for `window`, handing every event to `seen`.
async fn pump(robot: &mut Robot, window: Duration, mut seen: impl FnMut(Event)) -> Result<()> {
    let deadline = tokio::time::Instant::now() + window;
    while let Some(left) = deadline.checked_duration_since(tokio::time::Instant::now()) {
        let Ok(event) = tokio::time::timeout(left, robot.next_event()).await else {
            break;
        };
        seen(event?);
    }
    Ok(())
}

/// Kilobits per second, by integer arithmetic: bytes x 8 per millisecond.
fn kbit_per_s(bytes: u64, window: Duration) -> u64 {
    let millis = window.as_millis().max(1);
    u64::try_from(u128::from(bytes) * 8 / millis).unwrap_or(u64::MAX)
}

/// Frames per second with one decimal, also in integers.
fn fps(frames: u64, window: Duration) -> String {
    let millis = window.as_millis().max(1);
    let tenths = u64::try_from(u128::from(frames) * 10_000 / millis).unwrap_or(u64::MAX);
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn stats_line(window: StreamStats, elapsed: Duration, total: Duration) -> String {
    format!(
        "video {} kbit/s {} fps | audio {} kbit/s | lost {}% ({}/{}) | {}s",
        kbit_per_s(window.video_bytes, elapsed),
        fps(window.video_frames, elapsed),
        kbit_per_s(window.audio_bytes, elapsed),
        window.loss_percent(),
        window.video_lost,
        window.video_sent(),
        total.as_secs()
    )
}

/// The four-line session summary, as `ebo stats` prints it and `ebo stream`
/// repeats on exit.
fn stats_summary(stats: StreamStats, elapsed: Duration) -> String {
    format!(
        "video     {:>6} kbit/s  {:>6} fps  {} frames\n\
         audio     {:>6} kbit/s  {:>6} fps  {} frames\n\
         lost      {}% ({} of {} frames)\n\
         keyframes {}, resyncs {}",
        kbit_per_s(stats.video_bytes, elapsed),
        fps(stats.video_frames, elapsed),
        stats.video_frames,
        kbit_per_s(stats.audio_bytes, elapsed),
        fps(stats.audio_frames, elapsed),
        stats.audio_frames,
        stats.loss_percent(),
        stats.video_lost,
        stats.video_sent(),
        stats.keyframes,
        stats.resyncs
    )
}

/// Stream for a while and report what arrived.
async fn stats_cmd(robot: &mut Robot, seconds: u64) -> Result<()> {
    let start = tokio::time::Instant::now();
    let mut format = None;
    pump(robot, Duration::from_secs(seconds), |event| {
        if let Event::Media(Media::Video {
            data,
            codec,
            keyframe: true,
            ..
        }) = event
        {
            format = format.or(Some((codec, ebo_rs::sps::dimensions(codec, &data))));
        }
    })
    .await?;
    println!("{}", stats_summary(robot.stats(), start.elapsed()));
    if let Some(format) = format {
        println!("video     {}", describe_video(format));
    }
    Ok(())
}

/// The codec and, when the parameter set gave one, the picture size. The robot
/// has no getter for the size, so a stream that carried no keyframe cannot say.
fn describe_video((codec, size): (u8, Option<(u32, u32)>)) -> String {
    let codec = ebo_rs::tutk::av::codec_name(codec);
    match size {
        Some((width, height)) => format!("{codec} {width}x{height}"),
        None => codec.to_string(),
    }
}

/// Send one `IOCtrl` and print the reply, or listen for a while. The reply
/// type defaults to the request type + 1, which is the TUTK convention.
async fn ioctl_cmd(
    robot: &mut Robot,
    io_type: Option<u32>,
    payload: &[u8],
    listen: Option<u64>,
    wait: Option<u32>,
    timeout: u64,
) -> Result<()> {
    if let Some(io_type) = io_type {
        robot.send_io(io_type, payload).await?;
    }

    if let Some(seconds) = listen {
        return pump(robot, Duration::from_secs(seconds), |event| {
            if let Event::IoCtrl { io_type, data } = event {
                println!("0x{io_type:04x} {}", hex::encode(&data));
            }
        })
        .await;
    }

    let reply_type = wait
        .or_else(|| io_type.map(|io_type| io_type + 1))
        .context("nothing to wait for: pass an IOCtrl type, --wait or --listen")?;
    let data = wait_for(robot, Duration::from_secs(timeout), |event| match event {
        Event::IoCtrl { io_type, data } if *io_type == reply_type => Some(data.clone()),
        _ => None,
    })
    .await
    .with_context(|| format!("no 0x{reply_type:04x} reply"))?;
    println!("0x{reply_type:04x} {}", hex::encode(&data));
    Ok(())
}

/// Play what is written to `path` until it ends.
async fn relay_sound(path: PathBuf, commands: mpsc::Sender<Command>) {
    let relay = async {
        let mut file = tokio::fs::File::open(&path).await?;
        let mut buf = [0u8; 4096];
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0
                || commands
                    .send(Command::Say(buf[..n].to_vec()))
                    .await
                    .is_err()
            {
                return std::io::Result::Ok(());
            }
        }
    };
    if let Err(error) = relay.await {
        tracing::warn!(%error, "cannot play {}", path.display());
    }
}

/// Frames that wait for a slow reader before new ones are dropped.
const OUTPUT_BACKLOG: usize = 30;
/// How long the last frames may take to write.
const FINISH_TIMEOUT: Duration = Duration::from_secs(1);

/// A file or a pipe that never makes the session wait for its reader.
struct Output {
    queue: mpsc::Sender<Vec<u8>>,
    writer: JoinHandle<std::io::Result<()>>,
}

impl Output {
    fn new(mut file: impl AsyncWrite + Unpin + Send + 'static) -> Self {
        let (queue, mut queued) = mpsc::channel::<Vec<u8>>(OUTPUT_BACKLOG);
        let writer = tokio::spawn(async move {
            while let Some(data) = queued.recv().await {
                file.write_all(&data).await?;
                file.flush().await?;
            }
            Ok(())
        });
        Self { queue, writer }
    }

    /// Queue `data`. Returns false if the reader is too slow to take it.
    fn write(&self, data: Vec<u8>) -> Result<bool> {
        match self.queue.try_send(data) {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(_)) => Ok(false),
            Err(TrySendError::Closed(_)) => bail!("nothing reads the output any more"),
        }
    }

    async fn finish(self) -> Result<()> {
        drop(self.queue);
        tokio::time::timeout(FINISH_TIMEOUT, self.writer).await???;
        Ok(())
    }
}

/// The delimiter that opens the next frame. Sent early, it spares the reader the wait
/// for that frame to know that this one is complete.
fn frame_delimiter(codec: u8) -> &'static [u8] {
    match ebo_rs::tutk::av::codec_name(codec) {
        "H264" => &[0, 0, 0, 1, 0x09, 0xf0],
        "H265" => &[0, 0, 0, 1, 0x46, 0x01, 0x50],
        _ => &[],
    }
}

/// Silence in G.711 A-law.
const SILENCE: u8 = 0xd5;
/// Sound this late is replaced by silence.
const SOUND_LATE: Duration = Duration::from_millis(100);

/// The silence that fills `gap`.
fn silence(gap: Duration) -> Vec<u8> {
    let samples = gap.as_millis() * 8;
    vec![SILENCE; usize::try_from(samples).unwrap_or_default()]
}

/// Pass on the commands typed on stdin, until it closes or one is `quit`.
async fn read_commands(commands: mpsc::Sender<Command>) {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break,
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
        if commands.send(cmd).await.is_err() || last {
            break;
        }
    }
}

async fn stream_cmd(
    robot: &mut Robot,
    commands: &mpsc::Sender<Command>,
    audio_out: Option<PathBuf>,
    quiet: bool,
) -> Result<()> {
    tokio::spawn(read_commands(commands.clone()));
    let video = Output::new(tokio::io::stdout());
    let mut skipping = false;
    let sound = match audio_out {
        Some(path) => Some(Output::new(tokio::fs::File::create(&path).await?)),
        None => None,
    };
    let mut sound_until = tokio::time::Instant::now();
    let mut video_format = None;
    let mut audio_codec = None;
    let started = tokio::time::Instant::now();
    let mut last_stats = started;
    let mut last = StreamStats::default();

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            event = robot.next_event() => match event? {
                Event::Media(Media::Video { mut data, codec, keyframe, .. }) => {
                    // The robot re-encodes when the quality level or the
                    // encoder changes, so this is reported on every change,
                    // not just once. Only a keyframe carries the parameter set
                    // the size is read from, and the stream always starts with
                    // one.
                    if keyframe {
                        let format = (codec, ebo_rs::sps::dimensions(codec, &data));
                        if video_format.replace(format) != Some(format) {
                            tracing::info!("video codec: {}", describe_video(format));
                        }
                    }
                    data.extend_from_slice(frame_delimiter(codec));
                    if !skipping || keyframe {
                        skipping = !video.write(data)?;
                    }
                    let gap = sound_until.elapsed();
                    if let Some(sound) = &sound
                        && gap > SOUND_LATE
                    {
                        sound.write(silence(gap))?;
                        sound_until += gap;
                    }
                }
                Event::Media(Media::Audio { data, codec, .. }) => {
                    if audio_codec.replace(codec) != Some(codec) {
                        tracing::info!("audio codec: {}", ebo_rs::tutk::av::audio_codec_name(codec));
                    }
                    if let Some(sound) = &sound {
                        sound.write(data)?;
                        sound_until = tokio::time::Instant::now();
                    }
                }
                Event::Status(Status::Battery(b)) => tracing::info!("battery {}% charge={} {:.2}V", b.percent, b.charge, b.volts),
                Event::Status(Status::Param { id, value }) => tracing::info!("{id} = {value}"),
                Event::Status(Status::Patrol { enabled, .. }) => tracing::info!("{PATROL_ACTIVE} = {}", u8::from(enabled)),
                Event::IoCtrl { io_type, data } => tracing::debug!(
                    io_type = format!("0x{io_type:04x}"),
                    payload = %hex::encode(&data),
                    "IOCtrl reply"
                ),
                Event::Quit => break,
                Event::CommandDone { acknowledged } => {
                    if !acknowledged {
                        tracing::warn!("the robot did not acknowledge the command");
                    }
                }
            }
        }
        if !quiet && last_stats.elapsed() >= STATS_EVERY {
            let stats = robot.stats();
            eprintln!(
                "{}",
                stats_line(stats.since(last), last_stats.elapsed(), started.elapsed())
            );
            last = stats;
            last_stats = tokio::time::Instant::now();
        }
    }
    if !quiet {
        eprintln!("{}", stats_summary(robot.stats(), started.elapsed()));
    }
    video.finish().await?;
    if let Some(sound) = sound {
        sound.finish().await?;
    }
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
        StreamCmd::Audio { state } => Command::Audio(state == "on"),
        StreamCmd::Set { parameter, level } => {
            let (group, key) = parameter
                .split_once('-')
                .expect("every level is a group-key");
            Command::SetParam {
                group: group.to_string(),
                key: key.to_string(),
                value: ParamValue::Number(level),
            }
        }
        StreamCmd::Read { parameter } => Command::ReadParam(parameter),
        StreamCmd::Quality { level } => Command::Quality(level),
        StreamCmd::Video { state } => Command::Video(state == "on"),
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
        assert!(matches!(
            parse_control_line("video off").expect("video"),
            Command::Video(false)
        ));
        for parameter in LEVELS {
            assert!(matches!(
                parse_control_line(&format!("set {parameter} 40")).expect("set"),
                Command::SetParam { group, key, value: ParamValue::Number(40.0) }
                    if format!("{group}-{key}") == parameter
            ));
        }
        assert!(parse_control_line("set control-speed 101").is_err());
        assert!(parse_control_line("set power-sleep 1").is_err());
        assert!(matches!(
            parse_control_line("read power-sleep").expect("read"),
            Command::ReadParam(id) if id == "power-sleep"
        ));
        assert!(matches!(
            parse_control_line("quality auto").expect("quality"),
            Command::Quality(Level::Auto)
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
