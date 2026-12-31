#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod client;
mod credentials;
mod direct;
mod http;
mod remote;
mod wire;

pub use client::Client;
pub use credentials::Credentials;
pub use direct::{DirectReadMode, LocatedFile, Locations};
pub use remote::RemoteRepository;
