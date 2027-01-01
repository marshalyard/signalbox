//! signalbox keeps the platform as it was declared. The
//! [design](https://marshalyard.github.io/docs/design/signalbox.html) says why it is as it is.

pub mod client;
pub mod config;
pub mod function;
pub mod health;
pub mod logs;
pub mod metrics;
mod push;
pub mod route;
pub mod server;
pub mod state;
pub mod store;
pub mod subscription;
pub mod usage;
