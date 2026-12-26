//! High-level EBO robot: media, control and status in one event loop.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tokio::time::{Instant, Interval, MissedTickBehavior, interval};

use crate::config::Config;
use crate::ebo::mavlink::{self, ParamValue};
use crate::quality::{Adaptive, Level};
use crate::tutk::av::{AvEvent, AvSession, IOTYPE_ENCODING_SET, Media, encoding_set_payload};
use crate::tutk::iotc::Iotc;
use crate::tutk::rdt::RdtChannel;
use crate::tutk::speaker::{self, Speaker};

/// Housekeeping interval: timed commands, keepalives, stream-start retries.
/// One ticker rather than several keeps the `select!` branches -- and so the
/// futures cancelled on each loop -- to a minimum.
const TICK: Duration = Duration::from_millis(50);

/// The robot stops driving unless motor frames keep arriving, so a timed move
/// repeats its frame every tick.
const AV_KEEPALIVE: Duration = Duration::from_secs(10);
const RDT_KEEPALIVE: Duration = Duration::from_secs(1);

/// The robot turns its camera off after about a second without a session.
const CAMERA_OFF: Duration = Duration::from_secs(2);

/// How long a command waits for the robot's acknowledgement before it is
/// reported as not delivered, and how many unacknowledged frames are allowed
/// before the client says the control channel is being ignored.
const ACK_TIMEOUT: Duration = Duration::from_secs(2);
const UNACKED_CONTROL_WARN: usize = 8;

/// `dock` is a repeated command rather than a single one, matching the app.
const DOCK_FRAMES: u32 = 5;
const DOCK_EVERY: Duration = Duration::from_millis(150);
/// `undock` is a short forward pulse.
const UNDOCK_SPEED: f32 = 0.6;
const UNDOCK_PULSE: Duration = Duration::from_millis(800);

/// The robot's offset from UTC in seconds. It plans patrols in its local time.
const TIMEZONE: &str = "time-timezone";
/// What [`Command::ReadParam`] takes for the patrol, which is not a parameter.
pub const PATROL_ACTIVE: &str = "patrol-active";
/// A patrol that nobody stops ends after this many minutes. The robot ends it at the
/// first minute that equals the end's, whatever the hour.
const PATROL_MINUTES: u32 = 59;

/// A control command for the robot.
#[derive(Debug, Clone)]
pub enum Command {
    /// Drive for `duration_ms`; values in [-1, 1].
    Move {
        forward: f32,
        turn: f32,
        duration_ms: u64,
    },
    /// Stop immediately.
    Stop,
    /// Execute a named action.
    Action(Action),
    /// Send raw `MAVLink` bytes over `RDT`.
    RawMavlink(Vec<u8>),
    /// Write a named robot parameter, as `group-key`.
    SetParam {
        group: String,
        key: String,
        value: ParamValue,
    },
    /// Ask for a parameter, as `group-key`. The answer is a
    /// [`mavlink::Status::Param`].
    ReadParam(String),
    /// Start or stop the robot's audio feed. Reports no `CommandDone`: an AV
    /// `IOCtrl` is not acknowledged.
    Audio(bool),
    /// Play sound on the robot's speaker: headerless G.711 A-law, 8 kHz mono.
    /// Reports one `CommandDone` once everything queued has played.
    Play(Vec<u8>),
    /// Play live sound, in the format of [`Command::Play`]. What is late is skipped.
    Talk(Vec<u8>),
    /// Start or stop the robot's video feed. Stopping it opens a new session, as
    /// the camera stays on for the rest of this one. Reports no `CommandDone`, like
    /// [`Command::Audio`].
    Video(bool),
    /// Set the video quality. [`Level::Auto`] keeps the video on time. Reports no
    /// `CommandDone`, like [`Command::Audio`].
    Quality(Level),
    /// Set the encoder, by its [`encoding_set_payload`] type. Reports no
    /// `CommandDone`, like [`Command::Audio`].
    Codec(i32),
    /// Ask the event loop to stop.
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Dock,
    Undock,
    /// Shake to get free when stuck.
    Shake,
    /// Dash forward.
    Rush,
    EyesOn,
    EyesOff,
    /// Infrared light when it is dark.
    NightAuto,
    NightOn,
    NightOff,
    AvoidOn,
    AvoidOff,
    /// Store the fall arrest setting of the EBO Air. An EBO SE drives off an edge anyway.
    FallOn,
    FallOff,
    /// Drive around the room until stopped, for an hour at most. It needs the right
    /// time, which the robot gets from a time server.
    PatrolOn,
    /// End the patrol and go to the dock.
    PatrolOff,
    Sleep,
    Wake,
}

impl Action {
    /// Every action, in the order the CLI lists them.
    pub const ALL: [Self; 17] = [
        Self::Dock,
        Self::Undock,
        Self::Shake,
        Self::Rush,
        Self::EyesOn,
        Self::EyesOff,
        Self::NightAuto,
        Self::NightOn,
        Self::NightOff,
        Self::AvoidOn,
        Self::AvoidOff,
        Self::FallOn,
        Self::FallOff,
        Self::PatrolOn,
        Self::PatrolOff,
        Self::Sleep,
        Self::Wake,
    ];

    /// The action's canonical name, as accepted on the command line.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Dock => "dock",
            Self::Undock => "undock",
            Self::Shake => "shake",
            Self::Rush => "rush",
            Self::EyesOn => "eyes-on",
            Self::EyesOff => "eyes-off",
            Self::NightAuto => "night-auto",
            Self::NightOn => "night-on",
            Self::NightOff => "night-off",
            Self::AvoidOn => "avoid-on",
            Self::AvoidOff => "avoid-off",
            Self::FallOn => "fall-on",
            Self::FallOff => "fall-off",
            Self::PatrolOn => "patrol-on",
            Self::PatrolOff => "patrol-off",
            Self::Sleep => "sleep",
            Self::Wake => "wake",
        }
    }

    /// Every action's name, for building a CLI parser or listing the choices.
    #[must_use]
    pub fn names() -> [&'static str; 17] {
        Self::ALL.map(Self::name)
    }

    /// The frame that carries out the action, or begins to, if a single one does.
    fn frame(self) -> Option<Vec<u8>> {
        use ParamValue::{Number, Switch};

        let (group, key, value) = match self {
            Self::Dock | Self::Undock => return None,
            Self::Shake => return Some(mavlink::command_frame(mavlink::CMD_SHAKE)),
            Self::Rush => return Some(mavlink::command_frame(mavlink::CMD_RUSH)),
            Self::PatrolOn => return Some(mavlink::param_read_frame(TIMEZONE)),
            Self::PatrolOff => return Some(mavlink::patrol_list_frame()),
            Self::EyesOn => ("display", "enable", Switch(true)),
            Self::EyesOff => ("display", "enable", Switch(false)),
            // video-night_vision is 0 auto, 1 day, 2 night.
            Self::NightAuto => ("video", "night_vision", Number(0.0)),
            Self::NightOn => ("video", "night_vision", Number(2.0)),
            Self::NightOff => ("video", "night_vision", Number(1.0)),
            Self::AvoidOn => ("control", "auto_avoidance", Switch(true)),
            Self::AvoidOff => ("control", "auto_avoidance", Switch(false)),
            Self::FallOn => ("control", "fallarrest", Switch(true)),
            Self::FallOff => ("control", "fallarrest", Switch(false)),
            Self::Sleep => ("power", "sleep", Switch(true)),
            Self::Wake => ("power", "sleep", Switch(false)),
        };
        Some(mavlink::param_set_frame(group, key, value))
    }
}

impl std::fmt::Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// A name that matches no action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownAction(String);

impl std::fmt::Display for UnknownAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unknown action `{}`; expected one of: {}",
            self.0,
            Action::names().join(", ")
        )
    }
}

impl std::error::Error for UnknownAction {}

impl std::str::FromStr for Action {
    type Err = UnknownAction;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|action| action.name() == name)
            .ok_or_else(|| UnknownAction(name.to_string()))
    }
}

/// Event produced by the robot event loop.
#[derive(Debug, Clone)]
pub enum Event {
    Media(Media),
    /// A decoded status message from the control channel.
    Status(mavlink::Status),
    /// The robot's reply to an AV `IOCtrl`.
    IoCtrl {
        io_type: u32,
        data: Vec<u8>,
    },
    /// A command finished. `acknowledged` is false when the robot never
    /// confirmed the frames, which means the command had no effect.
    CommandDone {
        acknowledged: bool,
    },
    Quit,
}

/// A command that takes time, stepped by the event loop instead of blocking it.
enum Pending {
    /// Repeat a motor frame until `until`, then send a zero frame.
    Motion {
        forward: f32,
        turn: f32,
        until: Instant,
    },
    /// Send `frame` `left` more times, `every` apart.
    Repeat {
        frame: Vec<u8>,
        left: u32,
        every: Duration,
        next: Instant,
    },
    /// Waiting for the answer that a patrol needs to start or to end.
    Patrol { start: bool, deadline: Instant },
    /// All frames sent; waiting for the robot to acknowledge one of them.
    Confirm {
        deadline: Instant,
        acked_before: u64,
    },
}

/// Whether this client is driving the motors. A motor frame cancels whatever
/// the robot is doing on its own, docking included, so shutdown sends a stop
/// frame only in this case; the robot halts anyway once frames stop arriving.
fn driving(pending: Option<&Pending>) -> bool {
    matches!(pending, Some(Pending::Motion { .. }))
}

/// The file that remembers where a robot last answered. Its port only changes
/// when it reboots, and finding it again takes a scan.
fn address_file(uid: &str) -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("ebo").join(uid))
}

fn save_address(path: &Path, address: SocketAddr) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, address.to_string())
}

/// A connected robot.
pub struct Robot {
    cfg: Config,
    av: AvSession,
    rdt: RdtChannel,
    speaker: Speaker,
    cmd_rx: mpsc::Receiver<Command>,
    tick: Interval,
    pending: Option<Pending>,
    adaptive: Option<Adaptive>,
    last_av_keepalive: Instant,
    last_rdt_keepalive: Instant,
    reported_dead_control: bool,
    /// Acknowledgement count when the current command started.
    acked_before_command: u64,
}

impl Robot {
    /// Connect to the robot and start the AV and RDT channels.
    /// [`Command::Video`] starts the video.
    ///
    /// # Errors
    /// Returns an error if the IOTC, AV, or RDT setup fails, or if the
    /// configuration is invalid.
    pub async fn connect(cfg: &Config) -> Result<(Self, mpsc::Sender<Command>)> {
        let address_file = address_file(&cfg.uid);
        let last_address = address_file
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok()?.parse().ok());
        let iotc = Iotc::connect(
            &cfg.uid,
            &cfg.auth_key,
            cfg.robot_ip,
            cfg.robot_port,
            last_address,
        )
        .await
        .context("IOTC connect")?;
        tracing::info!("robot media address: {}", iotc.remote_addr());
        if let Some(path) = address_file
            && let Err(error) = save_address(&path, iotc.remote_addr())
        {
            tracing::debug!(%error, "cannot remember the robot's address");
        }
        let (sender, main_rx, rdt_rx, speaker_rx) = iotc.split();

        crate::tutk::av::send_client_hello_probe(&sender)
            .await
            .context("DTLS ClientHello probe")?;
        let start_token = cfg.start_token_payload()?;
        if start_token.is_none() {
            tracing::info!("no start_token configured; connecting without 0x9930");
        }
        let av = AvSession::start(
            sender.clone(),
            main_rx,
            &cfg.identity,
            &cfg.token,
            start_token.as_deref(),
        )
        .await
        .context("AV login/stream start")?;

        let rdt = RdtChannel::open(sender.clone(), rdt_rx).await?;

        let mut tick = interval(TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let now = Instant::now();
        Ok((
            Self {
                cfg: cfg.clone(),
                av,
                rdt,
                speaker: Speaker::new(sender, speaker_rx),
                cmd_rx,
                tick,
                pending: None,
                adaptive: None,
                last_av_keepalive: now,
                last_rdt_keepalive: now,
                reported_dead_control: false,
                acked_before_command: 0,
            },
            cmd_tx,
        ))
    }

    /// Wait for the next media/status event, servicing control commands,
    /// keepalives and timed commands along the way.
    ///
    /// # Errors
    /// Returns an error if the connection is lost or a command cannot be sent.
    pub async fn next_event(&mut self) -> Result<Event> {
        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(Command::Quit) | None => return Ok(Event::Quit),
                        Some(cmd) => if let Some(event) = self.start_command(cmd).await? {
                            return Ok(event);
                        }
                    }
                }
                _ = self.tick.tick() => {
                    if let Some(event) = self.housekeeping().await? {
                        return Ok(event);
                    }
                }
                event = self.av.next_event() => return Ok(match event? {
                    AvEvent::Media(media) => {
                        self.adapt_quality(&media).await?;
                        Event::Media(media)
                    }
                    AvEvent::IoCtrl { io_type, data } => Event::IoCtrl { io_type, data },
                }),
                served = self.speaker.serve() => served?,
                status = self.rdt.recv(Duration::from_millis(500)) => {
                    if let Some(payload) = status?
                        && let Some(event) = decode_status(&payload)
                    {
                        self.follow_patrol(&event).await?;
                        return Ok(event);
                    }
                }
            }
        }
    }

    /// Media counters for this session.
    #[must_use]
    pub fn stats(&self) -> crate::tutk::av::StreamStats {
        self.av.stats()
    }

    /// Send an AV `IOCtrl`; the reply arrives as [`Event::IoCtrl`].
    ///
    /// # Errors
    /// Returns an error if the packet cannot be sent.
    pub async fn send_io(&mut self, io_type: u32, data: &[u8]) -> Result<()> {
        self.av.send_io(io_type, data).await
    }

    /// Stop the streams and release the robot's session, stopping the motors
    /// only if this client was driving.
    ///
    /// Call this before dropping the robot: it keeps serving a session that was
    /// not closed for about a minute, at the expense of the next one.
    ///
    /// # Errors
    /// Returns an error if the shutdown packets cannot be sent.
    pub async fn shutdown(&mut self) -> Result<()> {
        if driving(self.pending.as_ref()) {
            self.rdt.send(&mavlink::motor_frame(0.0, 0.0)).await?;
        }
        self.pending = None;
        if self.speaker.is_open() {
            self.av.speaker(false).await?;
        }
        self.av.stop().await
    }

    /// Send what begins an action, and return what is left to do.
    async fn start_action(&mut self, action: Action, now: Instant) -> Result<Pending> {
        let Some(frame) = action.frame() else {
            return Ok(match action {
                Action::Undock => Pending::Motion {
                    forward: UNDOCK_SPEED,
                    turn: 0.0,
                    until: now + UNDOCK_PULSE,
                },
                _ => dock(now),
            });
        };
        self.rdt.send(&frame).await?;
        let deadline = now + ACK_TIMEOUT;
        Ok(match action {
            Action::PatrolOn | Action::PatrolOff => Pending::Patrol {
                start: action == Action::PatrolOn,
                deadline,
            },
            _ => Pending::Confirm {
                deadline,
                acked_before: self.acked_before_command,
            },
        })
    }

    /// Start or end the patrol with the answer it waited for, and delete the ones that
    /// are over, which the robot keeps.
    async fn follow_patrol(&mut self, event: &Event) -> Result<()> {
        let start = match self.pending {
            Some(Pending::Patrol { start, .. }) => Some(start),
            _ => None,
        };
        let now = Instant::now();
        match event {
            Event::Status(mavlink::Status::Param { id, value })
                if id == TIMEZONE && start == Some(true) =>
            {
                let minute = minute_of_day(*value);
                let acked_before = self.rdt.acknowledged();
                self.rdt
                    .send(&mavlink::patrol_set_frame(minute, minute + PATROL_MINUTES))
                    .await?;
                self.pending = Some(Pending::Confirm {
                    deadline: now + ACK_TIMEOUT,
                    acked_before,
                });
            }
            Event::Status(mavlink::Status::Patrol { id, enabled }) => {
                let end = start == Some(false);
                if *id != 0 && (end || !enabled) {
                    self.rdt.send(&mavlink::patrol_delete_frame(*id)).await?;
                }
                if end {
                    self.pending = Some(dock(now));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Change the quality when the video gets late, or stops being late.
    async fn adapt_quality(&mut self, media: &Media) -> Result<()> {
        if let (Media::Video { delay, .. }, Some(adaptive)) = (media, &mut self.adaptive)
            && let Some(level) = adaptive.frame(Instant::now(), *delay)
        {
            tracing::info!("video quality set to {level:?}");
            self.av.quality(level).await?;
        }
        Ok(())
    }

    /// Step whatever is due: a timed command, the keepalives, a stream-start
    /// retry. Returns an event when a timed command finishes.
    async fn housekeeping(&mut self) -> Result<Option<Event>> {
        let now = Instant::now();
        if now.duration_since(self.last_av_keepalive) >= AV_KEEPALIVE {
            self.last_av_keepalive = now;
            self.av.keepalive().await?;
        }
        if now.duration_since(self.last_rdt_keepalive) >= RDT_KEEPALIVE {
            self.last_rdt_keepalive = now;
            self.rdt.hello().await?;
        }
        self.rdt.resend().await?;
        self.av.resend_start_if_no_video().await?;
        self.warn_if_control_is_ignored();
        match self.speaker.step(now).await? {
            Some(speaker::Request::Open) => self.av.speaker(true).await?,
            Some(speaker::Request::Close { played }) => {
                self.av.speaker(false).await?;
                return Ok(Some(Event::CommandDone {
                    acknowledged: played,
                }));
            }
            None => {}
        }
        self.step_pending(now).await
    }

    /// Warn when the robot acknowledges none of the control frames sent, which
    /// otherwise looks like success: every command still "completes".
    fn warn_if_control_is_ignored(&mut self) {
        if !self.reported_dead_control
            && self.rdt.acknowledged() == 0
            && self.rdt.unacknowledged() >= UNACKED_CONTROL_WARN
        {
            self.reported_dead_control = true;
            tracing::warn!(
                sent = self.rdt.unacknowledged(),
                "the robot is not acknowledging any control frame; commands are \
                 reaching its transport but not its application, so they have no effect"
            );
        }
    }

    async fn step_pending(&mut self, now: Instant) -> Result<Option<Event>> {
        let Some(pending) = self.pending.as_mut() else {
            return Ok(None);
        };
        let (frame, done) = match pending {
            Pending::Motion {
                forward,
                turn,
                until,
            } => {
                if now >= *until {
                    (mavlink::motor_frame(0.0, 0.0), true)
                } else {
                    (mavlink::motor_frame(*forward, *turn), false)
                }
            }
            Pending::Repeat {
                frame,
                left,
                every,
                next,
            } => {
                if now < *next {
                    return Ok(None);
                }
                *left -= 1;
                *next = now + *every;
                (frame.clone(), *left == 0)
            }
            Pending::Patrol { deadline, .. } => {
                let late = now >= *deadline;
                if late {
                    self.pending = None;
                }
                return Ok(late.then_some(Event::CommandDone {
                    acknowledged: false,
                }));
            }
            Pending::Confirm {
                deadline,
                acked_before,
            } => {
                let (deadline, acked_before) = (*deadline, *acked_before);
                return Ok(self.confirm(now, deadline, acked_before));
            }
        };
        if done {
            self.pending = Some(Pending::Confirm {
                deadline: now + ACK_TIMEOUT,
                acked_before: self.acked_before_command,
            });
        }
        self.rdt.send(&frame).await?;
        Ok(None)
    }

    /// A command is done once the robot has acknowledged at least one of its
    /// frames. One ack is enough: a timed move sends many, and the point is
    /// whether the robot accepted the command at all.
    fn confirm(&mut self, now: Instant, deadline: Instant, acked_before: u64) -> Option<Event> {
        let acknowledged = self.rdt.acknowledged() > acked_before;
        if acknowledged || now >= deadline {
            self.pending = None;
            return Some(Event::CommandDone { acknowledged });
        }
        None
    }

    /// Begin a command. Every command reports through [`Robot::step_pending`]
    /// once its frames are sent and acknowledged.
    async fn start_command(&mut self, cmd: Command) -> Result<Option<Event>> {
        let now = Instant::now();
        self.acked_before_command = self.rdt.acknowledged();
        match cmd {
            Command::Quit => return Ok(Some(Event::Quit)),
            Command::Stop => {
                self.pending = None;
                self.rdt.send(&mavlink::motor_frame(0.0, 0.0)).await?;
            }
            Command::RawMavlink(bytes) => self.rdt.send(&bytes).await?,
            Command::Audio(on) => {
                self.av.audio(on).await?;
                return Ok(None);
            }
            Command::Play(sound) => {
                self.speaker.queue(&sound);
                return Ok(None);
            }
            Command::Talk(sound) => {
                self.speaker.queue_live(&sound);
                return Ok(None);
            }
            Command::Video(on) => {
                self.av.video(on).await?;
                if !on {
                    self.av.stop().await?;
                    tokio::time::sleep(CAMERA_OFF).await;
                    let (robot, _) = Self::connect(&self.cfg).await?;
                    (self.av, self.rdt, self.speaker) = (robot.av, robot.rdt, robot.speaker);
                }
                return Ok(None);
            }
            Command::Quality(level) => {
                self.adaptive = (level == Level::Auto).then(|| Adaptive::new(now));
                let level = self.adaptive.as_ref().map_or(level, |_| Adaptive::START);
                self.av.quality(level).await?;
                return Ok(None);
            }
            Command::Codec(encode_type) => {
                self.av
                    .send_io(IOTYPE_ENCODING_SET, &encoding_set_payload(encode_type))
                    .await?;
                return Ok(None);
            }
            Command::SetParam { group, key, value } => {
                self.rdt
                    .send(&mavlink::param_set_frame(&group, &key, value))
                    .await?;
            }
            Command::ReadParam(id) => {
                let frame = if id == PATROL_ACTIVE {
                    mavlink::patrol_list_frame()
                } else {
                    mavlink::param_read_frame(&id)
                };
                self.rdt.send(&frame).await?;
                return Ok(None);
            }
            Command::Move {
                forward,
                turn,
                duration_ms,
            } => {
                self.pending = Some(Pending::Motion {
                    forward,
                    turn,
                    until: now + Duration::from_millis(duration_ms),
                });
                return self.step_pending(now).await;
            }
            Command::Action(action) => {
                self.pending = Some(self.start_action(action, now).await?);
                return Ok(None);
            }
        }
        self.pending = Some(Pending::Confirm {
            deadline: now + ACK_TIMEOUT,
            acked_before: self.acked_before_command,
        });
        Ok(None)
    }
}

/// The current minute of the robot's day, `offset` seconds from UTC.
fn minute_of_day(offset: f32) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "whole seconds within a day"
    )]
    let offset = offset as i64;
    let utc = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_secs().cast_signed());
    u32::try_from((utc + offset).rem_euclid(86400) / 60).unwrap_or_default()
}

fn dock(now: Instant) -> Pending {
    Pending::Repeat {
        frame: mavlink::command_frame(mavlink::CMD_DOCK),
        left: DOCK_FRAMES,
        every: DOCK_EVERY,
        next: now,
    }
}

/// Decode the first status message in an RDT payload. Frames this client does
/// not decode are logged at debug with their payload, which is how the next
/// sensor gets identified.
fn decode_status(payload: &[u8]) -> Option<Event> {
    for frame in mavlink::frames(payload) {
        if let Some(status) = mavlink::Status::decode(&frame) {
            return Some(Event::Status(status));
        }
        tracing::debug!(
            msgid = frame.msgid,
            len = frame.payload.len(),
            payload = %hex::encode(frame.payload),
            "unhandled MAVLink message"
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_action_has_a_unique_name_that_parses_back() {
        let mut names = Action::names().to_vec();
        names.sort_unstable();
        let unique = names.len();
        names.dedup();
        assert_eq!(names.len(), unique, "action names must be unique");

        for action in Action::ALL {
            assert_eq!(action.name().parse::<Action>().unwrap(), action);
            assert_eq!(action.to_string(), action.name());
        }
    }

    #[test]
    fn unknown_action_lists_the_valid_ones() {
        let err = "fly".parse::<Action>().unwrap_err().to_string();
        assert!(err.contains("unknown action `fly`"), "{err}");
        assert!(err.contains("eyes-on"), "{err}");
    }

    #[test]
    fn only_docking_and_undocking_take_several_frames() {
        for action in Action::ALL {
            let expected = matches!(action, Action::Dock | Action::Undock);
            assert_eq!(action.frame().is_none(), expected, "{action}");
        }
    }

    #[test]
    fn a_day_has_minutes_on_both_sides_of_utc() {
        let utc = minute_of_day(0.0);
        let difference = |offset| (minute_of_day(offset) + 1440 - utc) % 1440;
        assert!((60..=61).contains(&difference(3600.0)));
        assert!((1140..=1141).contains(&difference(-18000.0)));
    }

    /// A dock sequence must not count as driving, or shutdown cancels it.
    #[test]
    fn only_client_motion_counts_as_driving() {
        let now = Instant::now();
        assert!(!driving(None));
        assert!(!driving(Some(&Pending::Repeat {
            frame: mavlink::command_frame(mavlink::CMD_DOCK),
            left: 1,
            every: DOCK_EVERY,
            next: now,
        })));
        assert!(!driving(Some(&Pending::Confirm {
            deadline: now,
            acked_before: 0,
        })));
        assert!(driving(Some(&Pending::Motion {
            forward: 0.5,
            turn: 0.0,
            until: now,
        })));
    }
}
