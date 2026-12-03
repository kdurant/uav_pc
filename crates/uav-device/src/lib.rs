//! UAV 采集卡设备协议与命令封装。
//!
//! 该 crate 不依赖 Tauri，供上位机 GUI 与命令行工具共用：
//! - `protocol`：UDP 帧编解码
//! - `status`：系统状态解析
//! - `network`：UDP socket 收发
//! - `nanjing_20k`：AA55 激光器协议
//! - `motor`：CANopen 电机命令
//! - `config`：config.toml 模型
//! - `session`：设备会话（请求-响应、状态查询、激光器/电机控制）

pub mod config;
pub mod motor;
pub mod nanjing_20k;
pub mod network;
pub mod protocol;
pub mod session;
pub mod ssd;
pub mod status;

pub use config::AppConfig;
pub use network::UdpNetwork;
pub use protocol::{DestAddr, Frame, SourceAddr};
pub use session::{DeviceSession, DiscoveredDevice, LaserAction, MotorAction};
pub use ssd::{SsdDirectory, SsdFile};
pub use status::SystemStatus;
