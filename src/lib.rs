//! A standalone Enabot EBO SE controller.
//!
//! The crate implements the LAN subset of TUTK/Kalay (IOTC discovery, DTLS-PSK,
//! AV media, RDT control) plus the EBO's local credential discovery and
//! `MAVLink` control dialect. No external SDK is used, loaded, or linked.

mod random;

pub mod config;
pub mod ebo;
pub mod quality;
pub mod robot;
pub mod sps;
pub mod tutk;
