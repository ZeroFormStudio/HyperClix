//! Desktop and App projection, input, audio and file drops.
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

pub mod audio;
mod drop;
mod input;
mod resource;
mod screen;

pub use drop::DropReceipt;
pub use screen::{MouseAction, Screen};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
/// Requested App canvas. Leaving `width`, `height`, or `density` as `None`
/// lets the phone use its own native display resolution and density.
pub struct AppOptions {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub density: Option<u32>,
    pub prefer_phone_ime: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScreenConfiguration {
    pub phone_ip: Ipv4Addr,
    pub screen_id: u32,
    pub session_id: u64,
    pub port: u16,
    pub width: u32,
    pub height: u32,
    pub real_width: u32,
    pub real_height: u32,
    pub landscape: bool,
    pub app_name: String,
    pub configuration: u32,
    pub support_max: u32,
    pub supports_volume: bool,
    pub volume_value: i32,
}

#[derive(Clone, Debug)]
pub enum ScreenEvent {
    ConfigurationChanged(ScreenConfiguration),
    AudioFocusChanged(audio::AudioFocus),
    Message { message_type: u8, payload: Vec<u8> },
    Closed(String),
    Error(String),
}
