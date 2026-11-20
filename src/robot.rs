//! High-level EBO robot: media, control and status in one event loop.

use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::config::Config;
use crate::ebo::mavlink;
use crate::tutk::av::{AvSession, Media};
use crate::tutk::iotc::Iotc;
use crate::tutk::rdt::RdtChannel;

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
    /// Ask the event loop to stop.
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Dock,
    Undock,
    EyesOn,
    EyesOff,
    NightOn,
    NightOff,
    AvoidOn,
    AvoidOff,
    FallOn,
    FallOff,
    PatrolOn,
    PatrolOff,
    Sleep,
    Wake,
}

impl Action {
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "dock" => Self::Dock,
            "undock" => Self::Undock,
            "eyes-on" | "eyes_on" => Self::EyesOn,
            "eyes-off" | "eyes_off" => Self::EyesOff,
            "night-on" | "night_on" => Self::NightOn,
            "night-off" | "night_off" => Self::NightOff,
            "avoid-on" | "avoid_on" => Self::AvoidOn,
            "avoid-off" | "avoid_off" => Self::AvoidOff,
            "fall-on" | "fall_on" => Self::FallOn,
            "fall-off" | "fall_off" => Self::FallOff,
            "patrol-on" | "patrol_on" => Self::PatrolOn,
            "patrol-off" | "patrol_off" => Self::PatrolOff,
            "sleep" => Self::Sleep,
            "wake" => Self::Wake,
            _ => return None,
        })
    }

    fn param(self) -> Option<(&'static str, &'static str, f32)> {
        Some(match self {
            Self::EyesOn => ("display", "enable", 1.0),
            Self::EyesOff => ("display", "enable", 0.0),
            Self::NightOn => ("video", "night_vision", 1.0),
            Self::NightOff => ("video", "night_vision", 0.0),
            Self::AvoidOn => ("control", "auto_avoidance", 1.0),
            Self::AvoidOff => ("control", "auto_avoidance", 0.0),
            Self::FallOn => ("control", "fallarrest", 1.0),
            Self::FallOff => ("control", "fallarrest", 0.0),
            Self::PatrolOn => ("security_patrol", "enable", 1.0),
            Self::PatrolOff => ("security_patrol", "enable", 0.0),
            Self::Sleep => ("power", "sleep", 1.0),
            Self::Wake => ("power", "sleep", 0.0),
            Self::Dock | Self::Undock => return None,
        })
    }
}

/// Event produced by the robot event loop.
#[derive(Debug, Clone)]
pub enum Event {
    Media(Media),
    Battery(mavlink::BatteryStatus),
    CommandDone,
    Quit,
}

/// A connected robot.
pub struct Robot {
    av: AvSession,
    rdt: RdtChannel,
    cmd_rx: mpsc::Receiver<Command>,
    last_av_keepalive: Instant,
    last_rdt_keepalive: Instant,
}

impl Robot {
    /// Connect to the robot and start the AV and RDT channels.
    ///
    /// # Errors
    /// Returns an error if the IOTC, DTLS, AV, or RDT setup fails, or if the
    /// configuration is invalid.
    pub async fn connect(cfg: &Config) -> Result<(Self, mpsc::Sender<Command>)> {
        let iotc = Iotc::connect(&cfg.uid, &cfg.auth_key, cfg.robot_ip, cfg.robot_port)
            .await
            .context("IOTC connect")?;
        tracing::info!("robot media address: {}", iotc.remote_addr());
        let (sender, main_rx, rdt_rx) = iotc.split();

        let prefix = cfg.psk_identity_prefix.as_deref().unwrap_or("AUTHTKN_");
        crate::tutk::dtls::send_client_hello_probe(&sender, &cfg.identity, prefix)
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

        let mut rdt = RdtChannel::new(sender, rdt_rx);
        rdt.hello().await.ok();

        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let now = Instant::now();
        Ok((
            Self {
                av,
                rdt,
                cmd_rx,
                last_av_keepalive: now,
                last_rdt_keepalive: now,
            },
            cmd_tx,
        ))
    }

    /// Wait for the next media/status event, servicing control commands and
    /// keepalives along the way.
    ///
    /// # Errors
    /// Returns an error if the connection is lost or a command cannot be sent.
    pub async fn next_event(&mut self) -> Result<Event> {
        loop {
            // Send periodic keepalives even when the robot is quiet.
            self.maybe_keepalive().await?;

            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(Command::Quit) | None => return Ok(Event::Quit),
                        Some(cmd) => { self.run_command(cmd).await?; return Ok(Event::CommandDone); }
                    }
                }
                media = self.av.next_media() => {
                    return Ok(Event::Media(media?));
                }
                status = self.rdt.recv(Duration::from_millis(500)) => {
                    if let Some(payload) = status? {
                        if let Some(b) = mavlink::parse_battery(&payload) {
                            self.last_rdt_keepalive = Instant::now();
                            return Ok(Event::Battery(b));
                        }
                    }
                }
            }
        }
    }

    async fn maybe_keepalive(&mut self) -> Result<()> {
        let now = Instant::now();
        if now.duration_since(self.last_av_keepalive) >= Duration::from_secs(10) {
            self.av.send_io(0x1ff, &[0u8; 8]).await?;
            self.last_av_keepalive = now;
        }
        if now.duration_since(self.last_rdt_keepalive) >= Duration::from_secs(1) {
            self.rdt.hello().await.ok();
            self.last_rdt_keepalive = now;
        }
        Ok(())
    }

    async fn run_command(&mut self, cmd: Command) -> Result<()> {
        match cmd {
            Command::Stop => self.rdt.send(&mavlink::motor_frame(0.0, 0.0)).await?,
            Command::RawMavlink(bytes) => self.rdt.send(&bytes).await?,
            Command::Move {
                forward,
                turn,
                duration_ms,
            } => {
                let steps = (duration_ms / 50).max(1);
                for _ in 0..steps {
                    self.rdt.send(&mavlink::motor_frame(forward, turn)).await?;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                self.rdt.send(&mavlink::motor_frame(0.0, 0.0)).await?;
            }
            Command::Action(action) => self.run_action(action).await?,
            Command::Quit => {}
        }
        Ok(())
    }

    async fn run_action(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Dock => {
                for _ in 0..5 {
                    self.rdt
                        .send(&mavlink::command_frame(mavlink::CMD_DOCK))
                        .await?;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
            Action::Undock => {
                for _ in 0..6 {
                    self.rdt.send(&mavlink::motor_frame(0.5, 0.0)).await?;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                self.rdt.send(&mavlink::motor_frame(0.0, 0.0)).await?;
            }
            other => {
                if let Some((group, key, value)) = other.param() {
                    self.rdt
                        .send(&mavlink::param_set_frame(group, key, value))
                        .await?;
                }
            }
        }
        Ok(())
    }
}
