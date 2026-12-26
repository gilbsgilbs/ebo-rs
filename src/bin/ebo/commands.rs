//! The commands that do one thing and end.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::mpsc;

use ebo_rs::config::Config;
use ebo_rs::ebo::discover;
use ebo_rs::ebo::mavlink::{ParamValue, Status};
use ebo_rs::quality::Level;
use ebo_rs::robot::{Command, Event, Robot};
use ebo_rs::tutk::av::{
    Encoding, IOTYPE_ENCODING_GET, IOTYPE_ENCODING_GET_REPLY, IOTYPE_ENCODING_SET,
    IOTYPE_ENCODING_SET_REPLY, IOTYPE_QUALITY_GET, IOTYPE_QUALITY_GET_REPLY, IOTYPE_QUALITY_SET,
    IOTYPE_QUALITY_SET_REPLY, Quality, codec_name, encoding_set_payload, quality_set_payload,
};

use crate::cli::{CodecCmd, QualityCmd};

/// How long to wait for a status report or a command acknowledgement.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a parameter write waits for the acknowledgement and the echo.
const PARAM_ECHO_WINDOW: Duration = Duration::from_secs(3);

/// Pump the event loop until `want` accepts an event, or the timeout expires.
pub async fn wait_for<T>(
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

/// Run the event loop for `window`, handing every event to `seen`.
pub async fn pump(robot: &mut Robot, window: Duration, mut seen: impl FnMut(Event)) -> Result<()> {
    let deadline = tokio::time::Instant::now() + window;
    while let Some(left) = deadline.checked_duration_since(tokio::time::Instant::now()) {
        let Ok(event) = tokio::time::timeout(left, robot.next_event()).await else {
            break;
        };
        seen(event?);
    }
    Ok(())
}

pub async fn discover_cmd(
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

pub async fn status_cmd(robot: &mut Robot) -> Result<()> {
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

pub async fn run_one_command(
    robot: &mut Robot,
    commands: &mpsc::Sender<Command>,
    cmd: Command,
) -> Result<()> {
    let playing = match &cmd {
        Command::Play(sound) => Duration::from_millis(sound.len() as u64 / 8),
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
pub async fn param_cmd(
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
pub async fn quality_cmd(robot: &mut Robot, command: QualityCmd) -> Result<()> {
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
pub async fn codec_cmd(robot: &mut Robot, command: CodecCmd) -> Result<()> {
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

/// Send one `IOCtrl` and print the reply, or listen for a while. The reply
/// type defaults to the request type + 1, which is the TUTK convention.
pub async fn ioctl_cmd(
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
