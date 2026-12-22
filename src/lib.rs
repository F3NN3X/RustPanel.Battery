//! Battery levels of wireless devices for Rust Panel.
//!
//! `drivers`, `hid`, `win` and `refresh_policy` are copied from the battery
//! monitor app (docs/development.md says how to update them, and what differs),
//! so they keep that project's formatting. `devices` is its poll chain, without
//! the app's registry settings and history.

pub mod app;
pub mod config;
pub mod entries;
pub mod poller;
pub mod tracker;
#[allow(unsafe_code)]
mod watcher;

#[rustfmt::skip]
#[allow(clippy::all)]
pub mod devices;
#[rustfmt::skip]
#[allow(clippy::all, warnings, unsafe_code)]
pub mod drivers;
#[rustfmt::skip]
#[allow(clippy::all, unsafe_code)]
pub mod hid;
#[rustfmt::skip]
#[allow(clippy::all)]
pub mod refresh_policy;
#[rustfmt::skip]
#[allow(clippy::all, unsafe_code)]
pub mod win;
