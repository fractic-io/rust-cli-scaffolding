#![doc = include_str!("../README.md")]
#![feature(async_fn_track_caller)]

mod cli_error;
mod common_entities;
mod config;
mod files;
mod general;
mod processing;
mod tty;
mod user_input;

#[cfg(feature = "aws-base")]
mod aws;
#[cfg(feature = "docker")]
mod docker;
#[cfg(feature = "flutter")]
mod flutter;
#[cfg(feature = "git")]
mod git;
#[cfg(feature = "image")]
mod image;
#[cfg(feature = "networking")]
mod networking;

mod hdr;
pub use hdr::*;
