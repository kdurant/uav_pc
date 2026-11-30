//! 设备会话：封装 UDP 收发、请求-响应、状态查询与控制命令。
//!
//! GUI 与 CLI 共用同一套协议逻辑。会话内部持有一个后台接收任务，
//! 把收到的帧转发到 broadcast 通道，供请求-响应与状态订阅使用。

use crate::config::AppConfig;
use crate::motor::{self, MotorState};
use crate::nanjing_20k::{self, LaserStatus};
use crate::network::UdpNetwork;
use crate::protocol::{DestAddr, Frame, SourceAddr};
use crate::status::SystemStatus;
use serde::Serialize;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, Mutex};

/// 收到最后一帧后的状态读取超时
pub const STATUS_TIMEOUT_MS: u64 = 3000;
/// 设备发现广播窗口
const DISCOVER_WINDOW_MS: u64 = 400;
/// 发现重试次数（首次广播时后台接收任务可能尚未就绪）
const DISCOVER_RETRIES: usize = 3;

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredDevice {
    pub ip: String,
    pub port: u16,
}

/// 激光器操作
#[derive(Debug, Clone, Copy)]
pub enum LaserAction {
    Open,
    Close,
    /// 0 内触发 / 1 外触发
    Mode(u8),
    /// 电流（mA）
    Current(u32),
    /// 重频（Hz）
    Freq(u32),
    Status,
}

/// 电机操作
#[derive(Debug, Clone, Copy)]
pub enum MotorAction {
    Init,
    /// 速度（r/s）
    Run(i32),
    Stop,
    /// 绝对位置（编码器步数）
    MoveTo(i32),
    /// 回零方法
    Home(i32),
    HomeStop,
    Read,
}

pub struct DeviceSession {
    network: Arc<UdpNetwork>,
    frame_tx: broadcast::Sender<(Frame, SocketAddr)>,
    seq: AtomicU16,
    remote_port: u16,
    /// 请求-响应串行锁：激光器/电机命令期间独占应答通道
    op_lock: Mutex<()>,
    receiver: tokio::task::JoinHandle<()>,
}

impl DeviceSession {
    /// 绑定本地端口并启动接收任务
    pub async fn bind(config: &AppConfig) -> Result<Self, String> {
        let network = Arc::new(
            UdpNetwork::bind(&config.basic.local_ip, config.basic.local_port)
                .await
                .map_err(|e| {
                    let text = e.to_string();
                    let hint = if text.contains("in use") {
                        format!(
                            "端口 {} 已被占用，请先关闭正在运行的上位机 GUI",
                            config.basic.local_port
                        )
                    } else {
                        format!(
                            "请检查 config.toml [basic].local_ip = {:?} 是否为本机网卡地址",
                            config.basic.local_ip
                        )
                    };
                    format!("{e}\n提示：{hint}")
                })?,
        );

        let (frame_tx, _) = broadcast::channel::<(Frame, SocketAddr)>(256);
        let tx = frame_tx.clone();
        let net = network.clone();
        let receiver = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                match net.recv_from(&mut buf).await {
                    Ok((frame, addr)) => {
                        let _ = tx.send((frame, addr));
                    }
                    Err(e) => {
                        log::warn!("UDP receive error: {e}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        });

        Ok(Self {
            network,
            frame_tx,
            seq: AtomicU16::new(0),
            remote_port: config.basic.remote_port,
            op_lock: Mutex::new(()),
            receiver,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(Frame, SocketAddr)> {
        self.frame_tx.subscribe()
    }

    /// 设备地址（IP:remote_port）
    pub fn target(&self, ip: &str) -> Result<SocketAddr, String> {
        format!("{}:{}", ip.trim(), self.remote_port)
            .parse()
            .map_err(|e| format!("无效的设备地址 {ip:?}: {e}"))
    }

    fn next_seq(&self) -> u16 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    async fn send_frame(&self, target: SocketAddr, cmd: u16, data: Vec<u8>) -> Result<(), String> {
        let mut frame = Frame::new(cmd, SourceAddr::PC as u16, DestAddr::PS as u16, data);
        frame.seq = self.next_seq();
        self.network.send_to(&target, &frame).await
    }

    /// 发送命令，不等待应答
    pub async fn send_command(&self, ip: &str, cmd: u16, data: Vec<u8>) -> Result<(), String> {
        let target = self.target(ip)?;
        self.send_frame(target, cmd, data).await
    }

    /// 发送一帧并等待同一设备、同一命令码的应答
    pub async fn request(
        &self,
        target: SocketAddr,
        cmd: u16,
        data: Vec<u8>,
        timeout_ms: u64,
    ) -> Result<Vec<u8>, String> {
        // 先订阅再发送，避免应答早于订阅而丢失
        let mut rx = self.subscribe();
        self.send_frame(target, cmd, data).await?;

        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!("等待 0x{cmd:04x} 应答超时（{timeout_ms}ms）"));
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok((frame, addr))) => {
                    if frame.cmd == cmd && addr.ip() == target.ip() {
                        return Ok(frame.data);
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err("UDP 帧通道已关闭".into())
                }
                Err(_) => {
                    return Err(format!("等待 0x{cmd:04x} 应答超时（{timeout_ms}ms）"))
                }
            }
        }
    }

    /// 广播发现设备，多台设备全部返回
    pub async fn discover(&self, broadcast_search: bool, device_ip: &str) -> Result<Vec<DiscoveredDevice>, String> {
        if !broadcast_search && !device_ip.trim().is_empty() {
            device_ip
                .trim()
                .parse::<std::net::IpAddr>()
                .map_err(|_| format!("配置中的 device_ip 非法: {device_ip:?}"))?;
            return Ok(vec![DiscoveredDevice {
                ip: device_ip.trim().to_string(),
                port: self.remote_port,
            }]);
        }

        let mut found: Vec<DiscoveredDevice> = Vec::new();
        for attempt in 0..DISCOVER_RETRIES {
            let mut rx = self.subscribe();
            let mut frame = Frame::new(
                0x0100,
                SourceAddr::PC as u16,
                DestAddr::PS as u16,
                vec![0u8; 4],
            );
            frame.seq = self.next_seq();
            self.network.send_broadcast(&frame, self.remote_port).await?;

            let deadline =
                tokio::time::Instant::now() + Duration::from_millis(DISCOVER_WINDOW_MS);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match tokio::time::timeout(remaining, rx.recv()).await {
                    Ok(Ok((frame, addr))) if frame.cmd == 0x0100 => {
                        let ip = resolve_device_ip(&frame.data, &addr);
                        if !found.iter().any(|d| d.ip == ip) {
                            found.push(DiscoveredDevice {
                                ip,
                                port: self.remote_port,
                            });
                        }
                    }
                    Ok(Ok(_)) => continue,
                    Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(_)) => break,
                    Err(_) => break,
                }
            }

            if !found.is_empty() {
                break;
            }
            if attempt + 1 < DISCOVER_RETRIES {
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
        }

        found.sort_by(|a, b| a.ip.cmp(&b.ip));
        Ok(found)
    }

    /// 打开/关闭设备状态推送
    pub async fn set_status_stream(&self, ip: &str, enable: bool) -> Result<(), String> {
        let target = self.target(ip)?;
        let value: u32 = if enable { 1 } else { 0 };
        self.send_frame(target, 0x0102, value.to_be_bytes().to_vec())
            .await
    }

    /// 读取一帧设备状态（查询后自动关闭推送，避免影响后续 GUI 使用）
    pub async fn read_status(&self, ip: &str, timeout_ms: u64) -> Result<SystemStatus, String> {
        let target = self.target(ip)?;
        let mut rx = self.subscribe();
        self.set_status_stream(ip, true).await?;

        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let result = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break Err(format!("等待设备状态超时（{timeout_ms}ms）"));
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok((frame, addr)))
                    if frame.cmd == 0x0102 && addr.ip() == target.ip() =>
                {
                    break SystemStatus::parse(&frame.data)
                        .map_err(|e| format!("状态解析失败: {e}"));
                }
                Ok(Ok(_)) => continue,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(_)) => break Err("UDP 帧通道已关闭".into()),
                Err(_) => break Err(format!("等待设备状态超时（{timeout_ms}ms）")),
            }
        };

        // 尽力关闭推送，失败不影响本次查询结果
        if let Err(e) = self.set_status_stream(ip, false).await {
            log::warn!("关闭状态推送失败: {e}");
        }
        result
    }

    /// 设置信号采集模式（0x0f03）；PIN 模式下先下发触发阈值（0x0321）
    pub async fn set_trg_mode(
        &self,
        ip: &str,
        mode: u32,
        pin_threshold: u32,
    ) -> Result<(), String> {
        if mode > 2 {
            return Err(format!("无效的信号采集模式: {mode}"));
        }
        let target = self.target(ip)?;
        if mode == 2 {
            self.send_frame(target, 0x0321, pin_threshold.to_be_bytes().to_vec())
                .await?;
        }
        self.send_frame(target, 0x0f03, mode.to_be_bytes().to_vec())
            .await
    }

    // ===== 激光器（AA55 协议）=====

    pub async fn laser(
        &self,
        ip: &str,
        action: LaserAction,
    ) -> Result<Option<LaserStatus>, String> {
        let _guard = self.op_lock.lock().await;
        let target = self.target(ip)?;

        match action {
            LaserAction::Open | LaserAction::Close => {
                let open = matches!(action, LaserAction::Open);
                let payload = if open {
                    nanjing_20k::build_open()
                } else {
                    nanjing_20k::build_close()
                };
                let resp = self
                    .request(
                        target,
                        0x0200,
                        payload,
                        nanjing_20k::LASER_RESPONSE_TIMEOUT_MS,
                    )
                    .await?;
                if !nanjing_20k::matches_ack(&resp, nanjing_20k::open_ack()) {
                    return Err(format!(
                        "激光器{}失败，应答: {}",
                        if open { "打开" } else { "关闭" },
                        hex_bytes(&resp)
                    ));
                }
                Ok(None)
            }
            LaserAction::Mode(mode) => {
                let mode = match mode {
                    0 => nanjing_20k::OpenMode::InSide,
                    1 => nanjing_20k::OpenMode::OutSide,
                    _ => return Err("激光器模式取值必须为 0（内触发）或 1（外触发）".into()),
                };
                let resp = self
                    .request(
                        target,
                        0x0200,
                        nanjing_20k::build_set_mode(mode),
                        nanjing_20k::LASER_RESPONSE_TIMEOUT_MS,
                    )
                    .await?;
                if !nanjing_20k::matches_ack(&resp, nanjing_20k::mode_ack()) {
                    return Err(format!("激光器模式设置失败，应答: {}", hex_bytes(&resp)));
                }
                Ok(None)
            }
            LaserAction::Current(ma) => {
                if ma > 8000 {
                    return Err("激光器电流超出范围（0~8000 mA）".into());
                }
                // 部分固件对 0xC3 不应答，发送成功即视为完成
                self.send_frame(target, 0x0200, nanjing_20k::build_set_current(ma))
                    .await?;
                Ok(None)
            }
            LaserAction::Freq(hz) => {
                if hz == 0 || hz > 100_000 {
                    return Err("激光重频超出范围（1~100000 Hz）".into());
                }
                self.send_frame(target, 0x0201, hz.to_be_bytes().to_vec())
                    .await?;
                Ok(None)
            }
            LaserAction::Status => self.laser_status(target).await.map(Some),
        }
    }

    /// 连续下发 D2/D3/D1 并收集应答
    async fn laser_status(&self, target: SocketAddr) -> Result<LaserStatus, String> {
        let mut rx = self.subscribe();
        self.send_frame(
            target,
            0x0200,
            nanjing_20k::build_query_realtime_meanings(),
        )
        .await?;
        self.send_frame(target, 0x0200, nanjing_20k::build_query_status())
            .await?;
        self.send_frame(target, 0x0200, nanjing_20k::build_query_basic())
            .await?;

        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(nanjing_20k::LASER_RESPONSE_TIMEOUT_MS);
        let mut buf: Vec<u8> = Vec::new();
        let mut raw_recv: Vec<u8> = Vec::new();
        let mut meanings: Vec<u8> = Vec::new();
        let mut realtime: Option<LaserStatus> = None;
        let mut basic: Option<nanjing_20k::LaserBasicInfo> = None;

        loop {
            for (cmd, frame) in nanjing_20k::take_frames(&mut buf) {
                match cmd {
                    0xD2 => meanings = nanjing_20k::parse_realtime_meanings(&frame),
                    0xD3 => match nanjing_20k::parse_realtime_status(&frame, &meanings) {
                        Ok(status) => realtime = Some(status),
                        Err(e) => log::warn!("Laser realtime parse failed: {e}"),
                    },
                    0xD1 => match nanjing_20k::parse_basic_info(&frame) {
                        Ok(info) => basic = Some(info),
                        Err(e) => log::warn!("Laser basic parse failed: {e}"),
                    },
                    _ => {}
                }
            }

            if realtime.is_some() && basic.is_some() {
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait = if realtime.is_some() {
                remaining.min(Duration::from_millis(150))
            } else {
                remaining
            };

            match tokio::time::timeout(wait, rx.recv()).await {
                Ok(Ok((frame, addr))) if frame.cmd == 0x0200 && addr.ip() == target.ip() => {
                    raw_recv.extend_from_slice(&frame.data);
                    buf.extend_from_slice(&frame.data);
                }
                Ok(Ok(_)) => continue,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(_)) => break,
                Err(_) => {
                    if realtime.is_some() {
                        break;
                    }
                }
            }
        }

        let mut status = realtime.ok_or_else(|| {
            format!("未收到激光器实时信息（0xD3），已收到: {}", hex_bytes(&raw_recv))
        })?;
        status.basic = basic;
        Ok(status)
    }

    // ===== 电机 =====

    pub async fn motor(
        &self,
        ip: &str,
        action: MotorAction,
    ) -> Result<Option<MotorState>, String> {
        let _guard = self.op_lock.lock().await;
        let target = self.target(ip)?;

        match action {
            MotorAction::Init => {
                for cmd in motor::init_sequence() {
                    self.motor_write(target, &cmd.frame()).await?;
                }
                Ok(None)
            }
            MotorAction::Run(speed) => {
                if !(0..=3571).contains(&speed) {
                    return Err("电机速度超出范围（0~3571 r/s）".into());
                }
                for cmd in motor::run_sequence(speed as u16) {
                    self.motor_write(target, &cmd.frame()).await?;
                }
                Ok(None)
            }
            MotorAction::Stop => {
                for cmd in motor::stop_sequence() {
                    self.motor_write(target, &cmd.frame()).await?;
                }
                Ok(None)
            }
            MotorAction::MoveTo(position) => {
                for cmd in motor::move_to_sequence(position) {
                    self.motor_write(target, &cmd.frame()).await?;
                }
                Ok(None)
            }
            MotorAction::Home(method) => {
                if !(0..=35).contains(&method) {
                    return Err("回零方法超出范围（0~35）".into());
                }
                for cmd in motor::home_sequence(method) {
                    self.motor_write(target, &cmd.frame()).await?;
                }
                Ok(None)
            }
            MotorAction::HomeStop => {
                self.motor_write(target, &motor::MotorCmd::StopHoming.frame())
                    .await?;
                Ok(None)
            }
            MotorAction::Read => {
                let vel = self
                    .motor_read(target, &motor::read_velocity_frame())
                    .await?;
                let pos = self
                    .motor_read(target, &motor::read_position_frame())
                    .await?;
                let velocity = motor::parse_actual_velocity(&vel)
                    .ok_or_else(|| format!("解析电机速度失败: {}", hex_bytes(&vel)))?;
                let position = motor::parse_actual_position(&pos)
                    .ok_or_else(|| format!("解析电机位置失败: {}", hex_bytes(&pos)))?;
                Ok(Some(MotorState { position, velocity }))
            }
        }
    }

    async fn motor_write(&self, target: SocketAddr, frame: &[u8]) -> Result<(), String> {
        self.motor_step1(target, frame).await?;
        let resp = self.motor_finish(target).await?;
        if resp.len() != 7 {
            return Err(format!(
                "电机结束应答长度异常: {}（{}）",
                resp.len(),
                hex_bytes(&resp)
            ));
        }
        Ok(())
    }

    async fn motor_read(&self, target: SocketAddr, frame: &[u8]) -> Result<Vec<u8>, String> {
        self.motor_step1(target, frame).await?;
        let resp = self.motor_finish(target).await?;
        if resp.len() != 0x0b {
            return Err(format!(
                "电机读取应答长度异常: {}（{}）",
                resp.len(),
                hex_bytes(&resp)
            ));
        }
        Ok(resp)
    }

    async fn motor_step1(&self, target: SocketAddr, frame: &[u8]) -> Result<(), String> {
        if frame.is_empty() {
            return Err("电机命令为空".into());
        }
        let resp = self
            .request(
                target,
                0x0f00,
                vec![frame[0]],
                motor::MOTOR_RESPONSE_TIMEOUT_MS,
            )
            .await?;
        if !(resp.len() == 1 && resp[0] == 0x4f) {
            return Err(format!("电机未应答 0x4F（OpCode 阶段）: {}", hex_bytes(&resp)));
        }
        let resp = self
            .request(
                target,
                0x0f00,
                frame[1..].to_vec(),
                motor::MOTOR_RESPONSE_TIMEOUT_MS,
            )
            .await?;
        if !(resp.len() == 2 && resp[0] == 0x4f && resp[1] == 0x00) {
            return Err(format!("电机未应答 4F 00（数据阶段）: {}", hex_bytes(&resp)));
        }
        Ok(())
    }

    async fn motor_finish(&self, target: SocketAddr) -> Result<Vec<u8>, String> {
        let resp = self
            .request(target, 0x0f00, vec![0x4f], motor::MOTOR_RESPONSE_TIMEOUT_MS)
            .await?;
        self.send_frame(target, 0x0f00, vec![0x4f]).await?;
        Ok(resp)
    }

    // ===== 系统命令（0x0110）=====

    /// 执行设备端 shell 命令，返回逐行输出
    pub async fn system_cmd(&self, ip: &str, command: &str) -> Result<Vec<String>, String> {
        let target = self.target(ip)?;
        let mut rx = self.subscribe();
        self.send_frame(target, 0x0110, command.as_bytes().to_vec())
            .await?;

        let mut lines: Vec<String> = Vec::new();
        let mut started = false;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(3000);

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            // 首包等到总超时，之后静默 350ms 判定结束
            let wait = if started {
                remaining.min(Duration::from_millis(350))
            } else {
                remaining
            };
            match tokio::time::timeout(wait, rx.recv()).await {
                Ok(Ok((frame, addr)))
                    if frame.cmd == 0x0110 && addr.ip() == target.ip() =>
                {
                    started = true;
                    for line in String::from_utf8_lossy(&frame.data).lines() {
                        let line = line.trim();
                        if !line.is_empty() {
                            lines.push(line.to_string());
                        }
                    }
                }
                Ok(Ok(_)) => continue,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(_)) => break,
                Err(_) => break,
            }
        }

        Ok(lines)
    }
}

impl Drop for DeviceSession {
    fn drop(&mut self) {
        self.receiver.abort();
    }
}

/// 解析设备发现响应中的 IP：优先用数据区里的 IP 字符串，否则回退到报文源 IP
fn resolve_device_ip(data: &[u8], src: &SocketAddr) -> String {
    let from_data = String::from_utf8_lossy(data)
        .trim_end_matches('\0')
        .trim()
        .to_string();
    if from_data.parse::<std::net::IpAddr>().is_ok() {
        from_data
    } else {
        src.ip().to_string()
    }
}

pub fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
