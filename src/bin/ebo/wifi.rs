//! The QR code that changes the robot's network.

use std::io::BufWriter;
use std::path::Path;

use anyhow::{Context, Result};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use image::{ImageFormat, Luma};
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;

use ebo_rs::config::create_private;

/// The QR code that gives a paired robot another Wi-Fi network.
pub fn wifi_code(ssid: &str, password: &str) -> Result<QrCode> {
    QrCode::new(format!(
        "s={}&p={}&m=1",
        BASE64_STANDARD.encode(ssid),
        BASE64_STANDARD.encode(password)
    ))
    .map_err(anyhow::Error::msg)
}

/// Draw a code black on white, whatever the terminal's colours.
pub fn terminal_code(code: &QrCode) -> String {
    let lines: Vec<String> = code
        .render::<Dense1x2>()
        .build()
        .lines()
        .map(|line| format!("\x1b[30;107m{line}\x1b[0m"))
        .collect();
    lines.join("\n")
}

pub fn write_png(code: &QrCode, path: &Path) -> Result<()> {
    let file = create_private(path).with_context(|| format!("write {}", path.display()))?;
    code.render::<Luma<u8>>()
        .min_dimensions(800, 800)
        .build()
        .write_to(&mut BufWriter::new(file), ImageFormat::Png)?;
    Ok(())
}
