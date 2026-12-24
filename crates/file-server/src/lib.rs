//! 文件服务器：前台编辑发布项，统一常驻后台独占监听。
#![cfg(windows)]

mod config;
mod files;
mod http;
mod server;
mod version;

pub use config::*;
pub use files::availability;
pub use server::Controller;
