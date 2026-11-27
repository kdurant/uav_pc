//! 激光器（0x0200）与电机（0x0f00）透传控制。

use super::*;
use crate::nanjing_5k;

// ========== 激光器 / 电机（0x0200 / 0x0f00 透传） ==========

/// 激光器控制。
///
/// action:
/// - `open` / `close`：打开/关闭激光器
/// - `mode`：工作模式，value=0 内触发、1 外触发
/// - `current`：设置电流，value 单位 mA
/// - `freq`：设置重频，value 单位 Hz（0x0201，无应答）
/// - `status`：查询实时状态
#[tauri::command]
pub async fn laser_command(
    app: AppHandle,
    device_ip: String,
    action: String,
    value: Option<u32>,
) -> Result<Option<LaserStatus>, String> {
    // 根据 config.toml [radar].laser_type 选择激光器通信协议：
    // - nanjing_5k：5kHz 主控板协议（nanjing_5k）
    // - connet_20k：AA55 协议（laser）
    // - nanjing_20k / keopsys_20k：协议尚未确认，直接拒绝，避免用错协议操作激光器
    let laser_type = current_config(&app).radar.laser_type.trim().to_string();
    if laser_type.is_empty() {
        return Err("未配置激光器类型（config.toml [radar].laser_type）".into());
    }
    match laser_type.as_str() {
        "nanjing_5k" => return nanjing_5k_command(app, device_ip, action, value).await,
        // nanjing_20k 与 connet_20k 使用同一套 AA55 协议
        "nanjing_20k" | "connet_20k" => {}
        "keopsys_20k" => {
            return Err(format!(
                "激光器 {} 的通信协议尚未确认，暂不支持控制",
                laser_type
            ))
        }
        other => return Err(format!("不支持的激光器类型: {}", other)),
    }

    let _op = acquire_op_lock(&app).await;
    let target = device_target(&app, &device_ip).await?;
    let network = get_or_init_network(&app).await?;

    match action.as_str() {
        "open" | "close" => {
            let (payload, expect) = if action == "open" {
                (nanjing_20k::build_open(), nanjing_20k::open_ack())
            } else {
                (nanjing_20k::build_close(), nanjing_20k::open_ack())
            };
            let resp = request(
                &app,
                &network,
                target,
                0x0200,
                payload,
                nanjing_20k::LASER_RESPONSE_TIMEOUT_MS,
            )
            .await?;
            if !nanjing_20k::matches_ack(&resp, expect) {
                return Err(format!("激光器{}失败，应答: {}", if action == "open" { "打开" } else { "关闭" }, hex_bytes(&resp)));
            }
            log::info!("Laser {} ok", action);
            Ok(None)
        }
        "mode" => {
            let mode = match value {
                Some(0) => nanjing_20k::OpenMode::InSide,
                Some(1) => nanjing_20k::OpenMode::OutSide,
                _ => return Err("激光器模式取值必须为 0（内触发）或 1（外触发）".into()),
            };
            let resp = request(
                &app,
                &network,
                target,
                0x0200,
                nanjing_20k::build_set_mode(mode),
                nanjing_20k::LASER_RESPONSE_TIMEOUT_MS,
            )
            .await?;
            if !nanjing_20k::matches_ack(&resp, nanjing_20k::mode_ack()) {
                return Err(format!("激光器模式设置失败，应答: {}", hex_bytes(&resp)));
            }
            log::info!("Laser mode set to {:?}", mode);
            Ok(None)
        }
        "current" => {
            let current = value.ok_or("缺少电流值（mA）")?;
            if current > 8000 {
                return Err("激光器电流超出范围（0~8000 mA）".into());
            }
            // 部分 Connet 20k 固件对 0xC3 不返回应答，等待会误报超时。
            // 命令已通过串口透传发出，这里发送成功即视为完成。
            send_frame(
                &app,
                &network,
                target,
                0x0200,
                nanjing_20k::build_set_current(current),
            )
            .await?;
            log::info!("Laser current set to {} mA", current);
            Ok(None)
        }
        "freq" => {
            let freq = value.ok_or("缺少重频值（Hz）")?;
            if freq == 0 || freq > 100_000 {
                return Err("激光重频超出范围（1~100000 Hz）".into());
            }
            send_frame(&app, &network, target, 0x0201, freq.to_be_bytes().to_vec()).await?;
            log::info!("Laser freq set to {} Hz", freq);
            Ok(None)
        }
        "status" => {
            // 连续发送 D2/D3/D1，统一收集应答。
            // 逐条 request 等待会因迟到应答错位导致解析失败、状态轮询中断。
            let mut rx = subscribe_frames(&app).await;
            send_frame(
                &app,
                &network,
                target,
                0x0200,
                nanjing_20k::build_query_realtime_meanings(),
            )
            .await?;
            send_frame(
                &app,
                &network,
                target,
                0x0200,
                nanjing_20k::build_query_status(),
            )
            .await?;
            send_frame(
                &app,
                &network,
                target,
                0x0200,
                nanjing_20k::build_query_basic(),
            )
            .await?;

            let deadline = tokio::time::Instant::now()
                + std::time::Duration::from_millis(nanjing_20k::LASER_RESPONSE_TIMEOUT_MS);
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
                let remaining =
                    deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                // 拿到实时信息后只再给基本信息留一小段等待时间，避免拖慢轮询
                let wait = if realtime.is_some() {
                    remaining.min(std::time::Duration::from_millis(150))
                } else {
                    remaining
                };

                match tokio::time::timeout(wait, rx.recv()).await {
                    Ok(Ok((frame, addr)))
                        if frame.cmd == 0x0200 && addr.ip() == target.ip() =>
                    {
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
                format!(
                    "未收到激光器实时信息（0xD3），已收到: {}",
                    hex_bytes(&raw_recv)
                )
            })?;
            status.basic = basic;
            log::debug!("Laser status: {:?}", status);
            Ok(Some(status))
        }
        other => Err(format!("未知的激光器操作: {}", other)),
    }
}

/// 5kHz / 25uJ 激光器主控板控制。
///
/// 命令帧和状态帧格式见 doc/laser/5khz/。
async fn nanjing_5k_command(
    app: AppHandle,
    device_ip: String,
    action: String,
    value: Option<u32>,
) -> Result<Option<LaserStatus>, String> {
    let _op = acquire_op_lock(&app).await;
    let target = device_target(&app, &device_ip).await?;
    let network = get_or_init_network(&app).await?;

    let (frame, require_status) = match action.as_str() {
        "open" => (nanjing_5k::build_open(), false),
        "close" => (nanjing_5k::build_close(), false),
        "mode" => {
            let mode = value.ok_or("缺少激光器模式")?;
            if mode > 1 {
                return Err("激光器模式取值必须为 0（内触发）或 1（外触发）".into());
            }
            let mode = if mode == 0 {
                nanjing_20k::OpenMode::InSide
            } else {
                nanjing_20k::OpenMode::OutSide
            };
            (nanjing_5k::build_mode(mode), false)
        }
        "freq" => {
            let hz = value.ok_or("缺少重频值（Hz）")?;
            if !(1..=5000).contains(&hz) {
                return Err("5kHz 激光器重频范围为 1~5000 Hz".into());
            }
            (nanjing_5k::build_freq(hz), false)
        }
        "current" => {
            let ma = value.ok_or("缺少电流值（mA）")?;
            if ma > 8000 {
                return Err("5kHz 激光器电流范围为 0~8000 mA".into());
            }
            (nanjing_5k::build_current_ma(ma), false)
        }
        "pulse_width" => {
            let us = value.ok_or("缺少脉宽值（µs）")?;
            if !(50..=80).contains(&us) {
                return Err("5kHz 激光器脉宽范围为 50~80 µs".into());
            }
            (nanjing_5k::build_pulse_width(us as u16), false)
        }
        "clear_error" => (nanjing_5k::build_clear_error(), false),
        "status" => (nanjing_5k::build_query_status(), true),
        other => return Err(format!("未知的激光器操作: {}", other)),
    };

    if require_status {
        return nanjing_5k_query_status(&app, &network, target)
            .await
            .map(Some);
    }

    // 文档只定义了状态查询(0xFF)的应答帧，开光/关光/设频率/设电流/设脉宽
    // 等设置类命令没有 ACK。这里发送成功即视为完成，不再等待 0x0200 应答，
    // 否则每次操作都会白等 1 秒后误报超时。
    send_frame(&app, &network, target, 0x0200, frame).await?;
    Ok(None)
}

/// 查询 5kHz 主控板状态。
///
/// 激光器串口是总线结构，一次查询会返回多帧：主控第一帧(0x00)、主控
/// 第二帧(0x99)、驱动板(0x0A)、温控板(0x3C/0x3D)。设备端按串口接收
/// 分段透传，主控帧不一定在第一段里。这里在超时周期内多次重发查询
/// （每次重发都会把设备的 UDP 回包目标重新指回本机，抵消其它客户端抢占），
/// 收集 0x00/0x99/0x3C/0x3D，合并成一份完整状态。
async fn nanjing_5k_query_status(
    app: &AppHandle,
    network: &UdpNetwork,
    target: SocketAddr,
) -> Result<LaserStatus, String> {
    /// 两次查询之间的间隔；协议要求主控查询指令间隔 >= 150ms
    const POLL_INTERVAL_MS: u64 = 200;
    /// 拿到主控第一帧后，再等其它板卡帧的时间
    const SIBLING_GRACE_MS: u64 = 200;

    let mut rx = subscribe_frames(app).await;
    let timeout = std::time::Duration::from_millis(nanjing_20k::LASER_RESPONSE_TIMEOUT_MS);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut next_poll = tokio::time::Instant::now();
    let mut sibling_deadline: Option<tokio::time::Instant> = None;
    let mut buf: Vec<u8> = Vec::new();
    let mut received: Vec<u8> = Vec::new();
    let mut main_status: Option<LaserStatus> = None;
    let mut aux_status: Option<LaserStatus> = None;
    let mut ld_temp: Option<LaserStatus> = None;
    let mut shg_temp: Option<LaserStatus> = None;

    loop {
        for (addr, status) in nanjing_5k::take_status_frames(&mut buf) {
            match addr {
                nanjing_5k::MAIN_ADDR if main_status.is_none() => {
                    main_status = Some(status);
                    sibling_deadline = Some(
                        tokio::time::Instant::now()
                            + std::time::Duration::from_millis(SIBLING_GRACE_MS),
                    );
                }
                nanjing_5k::MAIN_ADDR_2 if aux_status.is_none() => aux_status = Some(status),
                nanjing_5k::TEMP_ADDR_LD if ld_temp.is_none() => ld_temp = Some(status),
                nanjing_5k::TEMP_ADDR_SHG if shg_temp.is_none() => shg_temp = Some(status),
                _ => {}
            }
        }

        if main_status.is_some() {
            let all_ready =
                aux_status.is_some() && ld_temp.is_some() && shg_temp.is_some();
            let grace_expired = sibling_deadline
                .map(|d| tokio::time::Instant::now() >= d)
                .unwrap_or(false);
            if all_ready || grace_expired {
                return Ok(merge_status(
                    main_status.take().unwrap(),
                    aux_status.take(),
                    ld_temp.take(),
                    shg_temp.take(),
                ));
            }
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }

        if now >= next_poll {
            send_frame(
                app,
                network,
                target,
                0x0200,
                nanjing_5k::build_query_status(),
            )
            .await?;
            next_poll = now + std::time::Duration::from_millis(POLL_INTERVAL_MS);
        }

        let wait_until = sibling_deadline
            .map(|d| d.min(next_poll))
            .unwrap_or(next_poll)
            .min(deadline);
        let wait = wait_until.saturating_duration_since(tokio::time::Instant::now());
        if wait.is_zero() {
            continue;
        }

        match tokio::time::timeout(wait, rx.recv()).await {
            Ok(Ok((frame, addr))) if frame.cmd == 0x0200 && addr.ip() == target.ip() => {
                received.extend_from_slice(&frame.data);
                buf.extend_from_slice(&frame.data);
            }
            Ok(Ok(_)) => continue,
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(_)) => break,
            Err(_) => continue, // 到下一次重发或等待其它板卡帧的时间点
        }
    }

    if let Some(main) = main_status.take() {
        return Ok(merge_status(
            main,
            aux_status.take(),
            ld_temp.take(),
            shg_temp.take(),
        ));
    }

    Err(format!(
        "5kHz 激光器未返回主控板状态帧（已收到: {}）",
        hex_bytes(&received)
    ))
}

/// 合并主控第一帧、第二帧和两块温控板的数据
fn merge_status(
    mut main: LaserStatus,
    aux: Option<LaserStatus>,
    ld_temp: Option<LaserStatus>,
    shg_temp: Option<LaserStatus>,
) -> LaserStatus {
    if let Some(aux) = aux {
        main.ld_current_ma = aux.ld_current_ma;
    }
    if let Some(temp) = ld_temp {
        main.ld_temp_c = temp.ld_temp_c;
        main.ld_temp_error = temp.ld_temp_error;
    }
    if let Some(temp) = shg_temp {
        main.shg_temp_c = temp.shg_temp_c;
        main.shg_temp_error = temp.shg_temp_error;
    }
    main
}

/// 电机控制单步：发送 OpCode → 发送数据 → 取应答 → 结束帧
async fn motor_step1(
    app: &AppHandle,
    network: &UdpNetwork,
    target: SocketAddr,
    frame: &[u8],
) -> Result<(), String> {
    if frame.is_empty() {
        return Err("电机命令为空".into());
    }
    // step1: 先发 OpCode
    let resp = request(
        app,
        network,
        target,
        0x0f00,
        vec![frame[0]],
        motor::MOTOR_RESPONSE_TIMEOUT_MS,
    )
    .await?;
    if !(resp.len() == 1 && resp[0] == 0x4f) {
        return Err(format!("电机未应答 0x4F（OpCode 阶段）: {}", hex_bytes(&resp)));
    }

    // step2: 再发其余数据
    let resp = request(
        app,
        network,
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

/// 电机收尾：主动发 0x4F 取应答，再发一次 0x4F 结束
async fn motor_finish(
    app: &AppHandle,
    network: &UdpNetwork,
    target: SocketAddr,
) -> Result<Vec<u8>, String> {
    let resp = request(
        app,
        network,
        target,
        0x0f00,
        vec![0x4f],
        motor::MOTOR_RESPONSE_TIMEOUT_MS,
    )
    .await?;
    // 结束帧：只发不等待
    send_frame(app, network, target, 0x0f00, vec![0x4f]).await?;
    Ok(resp)
}

/// 执行一条电机写命令（应答 7 字节）
async fn motor_write(
    app: &AppHandle,
    network: &UdpNetwork,
    target: SocketAddr,
    frame: &[u8],
) -> Result<(), String> {
    motor_step1(app, network, target, frame).await?;
    let resp = motor_finish(app, network, target).await?;
    if resp.len() != 7 {
        return Err(format!("电机结束应答长度异常: {}（{}）", resp.len(), hex_bytes(&resp)));
    }
    Ok(())
}

/// 执行一条电机读命令，返回 11 字节应答
async fn motor_read(
    app: &AppHandle,
    network: &UdpNetwork,
    target: SocketAddr,
    frame: &[u8],
) -> Result<Vec<u8>, String> {
    motor_step1(app, network, target, frame).await?;
    let resp = motor_finish(app, network, target).await?;
    if resp.len() != 0x0b {
        return Err(format!("电机读取应答长度异常: {}（{}）", resp.len(), hex_bytes(&resp)));
    }
    Ok(resp)
}

/// 电机控制。
///
/// action:
/// - `init`：初始化（故障复位/关机/暂停/速度模式/参数）
/// - `run`：速度模式运行，value 单位 r/s
/// - `stop`：速度清零
/// - `move_to`：绝对定位，value 单位编码器步数
/// - `home`：回零，value 为回零方法（默认 34）
/// - `home_stop`：停止回零
/// - `read`：读取实际位置与速度
#[tauri::command]
pub async fn motor_command(
    app: AppHandle,
    device_ip: String,
    action: String,
    value: Option<i32>,
) -> Result<Option<MotorState>, String> {
    let _op = acquire_op_lock(&app).await;
    let target = device_target(&app, &device_ip).await?;
    let network = get_or_init_network(&app).await?;

    match action.as_str() {
        "init" => {
            for cmd in motor::init_sequence() {
                motor_write(&app, &network, target, &cmd.frame()).await?;
            }
            log::info!("Motor initialized");
            Ok(None)
        }
        "run" => {
            let speed = value.ok_or("缺少目标速度")?;
            if !(0..=3571).contains(&speed) {
                return Err("电机速度超出范围（0~3571 r/s）".into());
            }
            for cmd in motor::run_sequence(speed as u16) {
                motor_write(&app, &network, target, &cmd.frame()).await?;
            }
            log::info!("Motor running at {} r/s", speed);
            Ok(None)
        }
        "stop" => {
            for cmd in motor::stop_sequence() {
                motor_write(&app, &network, target, &cmd.frame()).await?;
            }
            log::info!("Motor stopped");
            Ok(None)
        }
        "move_to" => {
            let position = value.ok_or("缺少目标位置")?;
            for cmd in motor::move_to_sequence(position) {
                motor_write(&app, &network, target, &cmd.frame()).await?;
            }
            log::info!("Motor moving to position {}", position);
            Ok(None)
        }
        "home" => {
            let method = value.unwrap_or(34);
            if !(0..=35).contains(&method) {
                return Err("回零方法超出范围（0~35）".into());
            }
            for cmd in motor::home_sequence(method) {
                motor_write(&app, &network, target, &cmd.frame()).await?;
            }
            log::info!("Motor homing started (method {})", method);
            Ok(None)
        }
        "home_stop" => {
            motor_write(
                &app,
                &network,
                target,
                &motor::MotorCmd::StopHoming.frame(),
            )
            .await?;
            log::info!("Motor homing stopped");
            Ok(None)
        }
        "read" => {
            let vel_resp = motor_read(&app, &network, target, &motor::read_velocity_frame()).await?;
            let pos_resp = motor_read(&app, &network, target, &motor::read_position_frame()).await?;
            let velocity = motor::parse_actual_velocity(&vel_resp)
                .ok_or_else(|| format!("解析电机速度失败: {}", hex_bytes(&vel_resp)))?;
            let position = motor::parse_actual_position(&pos_resp)
                .ok_or_else(|| format!("解析电机位置失败: {}", hex_bytes(&pos_resp)))?;
            Ok(Some(MotorState { position, velocity }))
        }
        other => Err(format!("未知的电机操作: {}", other)),
    }
}

// ========== 0x0efe 波长循环控制 ==========

/// 单个波长的目标位置
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct MotorCycleTarget {
    /// XRT（位置电机）目标位置
    pub xrt: i32,
    /// EPOS2（滤光片电机）目标位置
    pub epos2: u32,
}

/// 采集卡循环控制电机位置（0x0efe）。
///
/// 负载固定 42 字节：5 组 × (XRT i32 + EPOS2 u32，大端) + [40] 使能 + [41] 间隔秒。
/// 启用后设备会先回零，再按波长 1~5 循环切换；设备通过 0x0efe 上报异常状态。
fn build_motor_cycle_payload(
    enable: bool,
    interval_s: u32,
    targets: &[MotorCycleTarget],
) -> Vec<u8> {
    let mut payload = Vec::with_capacity(42);
    for target in targets.iter().take(5) {
        payload.extend_from_slice(&target.xrt.to_be_bytes());
        payload.extend_from_slice(&target.epos2.to_be_bytes());
    }
    payload.resize(40, 0);
    payload.push(if enable { 1 } else { 0 });
    // 停止时设备忽略间隔值，填 0 即可
    payload.push(if enable { interval_s as u8 } else { 0 });
    payload
}

#[tauri::command]
pub async fn motor_cycle_command(
    app: AppHandle,
    device_ip: String,
    enable: bool,
    interval_s: u32,
    targets: Vec<MotorCycleTarget>,
) -> Result<(), String> {
    if targets.len() != 5 {
        return Err(format!(
            "波长循环需要 5 组目标位置，当前为 {} 组",
            targets.len()
        ));
    }
    if enable && !(1..=255).contains(&interval_s) {
        return Err("循环间隔必须在 1~255 秒之间".into());
    }

    let payload = build_motor_cycle_payload(enable, interval_s, &targets);

    // 与 EPOS2 / XRT 透传共用串行锁：循环启用后串口由设备电机线程独占
    let _op = acquire_op_lock(&app).await;
    let network = get_or_init_network(&app).await?;
    let target = device_target(&app, &device_ip).await?;
    send_frame(&app, &network, target, 0x0efe, payload).await?;

    log::info!(
        "Motor cycle {} (interval {}s, targets {:?})",
        if enable { "start" } else { "stop" },
        interval_s,
        targets
    );
    Ok(())
}

// ========== 串口命令透传 ==========

/// 支持透传的命令码及设备端串口对应关系：
/// 0x0200 → /dev/ttyS1；0x0203 → /dev/ttyS3；0x0eff → /dev/ttyS5；0x0f00 → /dev/ttyS2
pub const PASSTHROUGH_PORTS: [(u16, &str); 4] = [
    (0x0200, "/dev/ttyS1"),
    (0x0203, "/dev/ttyS3"),
    (0x0eff, "/dev/ttyS5"),
    (0x0f00, "/dev/ttyS2"),
];

/// 单次透传允许的最大数据长度（字节）
const PASSTHROUGH_MAX_BYTES: usize = 4096;

/// 命令码对应的设备端串口；不在白名单返回 None
fn passthrough_port(cmd: u16) -> Option<&'static str> {
    PASSTHROUGH_PORTS
        .iter()
        .find(|(code, _)| *code == cmd)
        .map(|(_, port)| *port)
}

/// 一条透传回环数据（包含实际应答的命令码，便于排查设备返回了其他命令码的情况）
#[derive(Debug, Clone, Serialize)]
pub struct PassthroughResponse {
    pub cmd: u16,
    pub data: Vec<u8>,
}

/// 周期性/状态类帧：透传等待窗口内会持续上报，需过滤掉，避免误判为回环数据
const PASSTHROUGH_IGNORED_CMDS: [u16; 4] = [0x0100, 0x0102, 0x0300, 0x0efe];

/// 串口命令透传：把用户数据原样发给设备，由设备转发到对应串口。
/// 设备串口需在外部短接 RX/TX，才能把发送数据回环回来。
/// 等待窗口内收集目标设备返回的帧（过滤状态类帧，不限定命令码），由界面标注实际命令码。
#[tauri::command]
pub async fn passthrough_command(
    app: AppHandle,
    device_ip: String,
    cmd: u16,
    data: Vec<u8>,
    timeout_ms: Option<u64>,
) -> Result<Vec<PassthroughResponse>, String> {
    let port = passthrough_port(cmd)
        .ok_or_else(|| format!("不支持透传的命令码: 0x{:04x}", cmd))?;
    if data.is_empty() {
        return Err("发送数据不能为空".into());
    }
    if data.len() > PASSTHROUGH_MAX_BYTES {
        return Err(format!(
            "单次发送数据不能超过 {} 字节",
            PASSTHROUGH_MAX_BYTES
        ));
    }

    // 与激光器/电机共用同一把串行锁，避免应答互相串台
    let _op = acquire_op_lock(&app).await;
    let network = get_or_init_network(&app).await?;
    let target = device_target(&app, &device_ip).await?;

    // 先订阅再发送，避免设备应答早于订阅而丢失
    let mut rx = subscribe_frames(&app).await;
    let data_len = data.len();
    send_frame(&app, &network, target, cmd, data).await?;

    let wait_ms = timeout_ms.unwrap_or(600).clamp(100, 5000);
    log::info!(
        "Passthrough 0x{:04x} -> {} ({} bytes), wait {} ms",
        cmd,
        port,
        data_len,
        wait_ms
    );

    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(wait_ms);
    let mut responses: Vec<PassthroughResponse> = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok((frame, addr))) => {
                // 只接收目标设备返回的帧；过滤状态/预览等周期性帧，
                // 不限定命令码，便于发现设备改用其他命令码应答
                if addr.ip() == target.ip()
                    && !PASSTHROUGH_IGNORED_CMDS.contains(&frame.cmd)
                {
                    log::debug!(
                        "Passthrough response: cmd=0x{:04x}, len={}",
                        frame.cmd,
                        frame.data.len()
                    );
                    responses.push(PassthroughResponse {
                        cmd: frame.cmd,
                        data: frame.data,
                    });
                    if responses.len() >= 64 {
                        break;
                    }
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("UDP 帧通道已关闭".into())
            }
            Err(_) => break,
        }
    }

    Ok(responses)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_passthrough_port_mapping() {
        assert_eq!(passthrough_port(0x0200), Some("/dev/ttyS1"));
        assert_eq!(passthrough_port(0x0203), Some("/dev/ttyS3"));
        assert_eq!(passthrough_port(0x0eff), Some("/dev/ttyS5"));
        assert_eq!(passthrough_port(0x0f00), Some("/dev/ttyS2"));
        assert_eq!(passthrough_port(0x0300), None);
    }

    #[test]
    fn test_motor_cycle_payload_layout() {
        let targets = vec![
            MotorCycleTarget {
                xrt: 0x0102_0304,
                epos2: 0x0506_0708,
            },
            MotorCycleTarget {
                xrt: -2,
                epos2: 0x1112_1314,
            },
            MotorCycleTarget { xrt: 3, epos2: 4 },
            MotorCycleTarget { xrt: 5, epos2: 6 },
            MotorCycleTarget { xrt: 7, epos2: 8 },
        ];

        let payload = build_motor_cycle_payload(true, 9, &targets);
        assert_eq!(payload.len(), 42);
        assert_eq!(&payload[0..8], &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);
        assert_eq!(&payload[8..12], &(-2i32).to_be_bytes());
        assert_eq!(payload[40], 1);
        assert_eq!(payload[41], 9);

        let stop = build_motor_cycle_payload(false, 0, &targets);
        assert_eq!(stop.len(), 42);
        assert_eq!(stop[40], 0);
        assert_eq!(stop[41], 0);
    }
}
