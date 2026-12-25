//! The live session of `ebo stream`.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::Parser;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::task::JoinHandle;

use ebo_rs::ebo::mavlink::{ParamValue, Status};
use ebo_rs::quality::Level;
use ebo_rs::robot::{Action, Command, Event, PATROL_ACTIVE, Robot};
use ebo_rs::tutk::av::{Media, StreamStats};

use crate::cli::{VideoCodec, action_parser, axis_parser, level_parser};
use crate::video::{describe_video, stats_line, stats_summary};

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
    /// Select the encoder. The robot keeps the choice across sessions.
    Codec { codec: VideoCodec },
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

/// How often `ebo stream` reports throughput.
const STATS_EVERY: Duration = Duration::from_secs(5);

/// Play what is written to `path` until it ends.
pub async fn relay_sound(path: PathBuf, commands: mpsc::Sender<Command>) {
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

pub async fn stream_cmd(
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
        StreamCmd::Codec { codec } => Command::Codec(codec.encode_type()),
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
        assert!(matches!(
            parse_control_line("codec h264").expect("codec"),
            Command::Codec(0)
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
    }

    /// The error clap shows for a bad action has to name the valid ones.
    #[test]
    fn action_errors_list_the_choices() {
        let err = parse_control_line("action fly").unwrap_err().to_string();
        assert!(err.contains("eyes-on"), "{err}");
    }
}
