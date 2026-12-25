//! Still images and statistics.

use std::time::Duration;

use anyhow::{Context, Result};

use ebo_rs::robot::{Event, Robot};
use ebo_rs::tutk::av::{Media, StreamStats};

use crate::commands::{pump, wait_for};

/// Wait for the first keyframe and write it out. A keyframe is a complete
/// IDR, so the file decodes on its own.
pub async fn snapshot_cmd(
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

pub fn stats_line(window: StreamStats, elapsed: Duration, total: Duration) -> String {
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
pub fn stats_summary(stats: StreamStats, elapsed: Duration) -> String {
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
pub async fn stats_cmd(robot: &mut Robot, seconds: u64) -> Result<()> {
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
pub fn describe_video((codec, size): (u8, Option<(u32, u32)>)) -> String {
    let codec = ebo_rs::tutk::av::codec_name(codec);
    match size {
        Some((width, height)) => format!("{codec} {width}x{height}"),
        None => codec.to_string(),
    }
}
