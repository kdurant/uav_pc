use commands::NetworkState;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::Emitter;
use tauri::Manager;
use tokio::sync::{broadcast, Mutex};

mod commands;
mod config;
mod device_sftp;
mod nanjing_20k;
mod nanjing_5k;
mod motor;
mod network;
mod nocodb;
mod pointcloud;
mod preview;
mod protocol;
mod replay;
mod status;

/// 预览推送间隔的允许范围（ms）
pub(crate) const PREVIEW_REFRESH_MIN_MS: u64 = 10;
pub(crate) const PREVIEW_REFRESH_MAX_MS: u64 = 2000;

/// 预览波形推送间隔（ms），由界面实时设置，默认 50ms
pub(crate) static PREVIEW_REFRESH_MS: AtomicU64 = AtomicU64::new(50);

/// 后台 UDP 监听任务：唯一 socket 消费者，将所有帧分发到 broadcast channel
async fn background_udp_listener(
    app: tauri::AppHandle,
    frame_tx: broadcast::Sender<(crate::protocol::Frame, std::net::SocketAddr)>,
) {
    // 等待网络初始化：网络在首个命令下发时创建，可能晚于窗口加载，
    // 因此一直等待（此前限制 10 秒会在前端加载慢时放弃，导致收不到状态帧）
    let network = loop {
        let state = app.state::<Arc<Mutex<NetworkState>>>();
        let guard = state.lock().await;
        if let Some(net) = guard.network.clone() {
            drop(guard);
            break net;
        }
        drop(guard);
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    };

    let mut last_preview_emit: Option<Instant> = None;
    // 复用接收缓冲区：预览 100Hz 时避免每帧 64KB 分配
    let mut recv_buf = vec![0u8; 65536];

    loop {
        match network.recv_from(&mut recv_buf).await {
            Ok((frame, addr)) => {
                // 检查是否有已连接的设备，如果有则只处理来自该设备的帧
                let connected = {
                    let state = app.state::<Arc<Mutex<NetworkState>>>();
                    let guard = state.lock().await;
                    guard.connected_device.clone()
                };

                let from_connected = match &connected {
                    Some(conn) => addr.ip() == conn.ip(),
                    None => false,
                };

                // 0x0100 设备发现响应始终允许（发现阶段可能未连接）
                // 0x0102 和 0x0300 只处理来自已连接设备的数据
                if frame.cmd == 0x0102 {
                    if from_connected {
                        match status::SystemStatus::parse(&frame.data) {
                            Ok(sys_status) => {
                                log::debug!("Received system status from {}", addr);
                                {
                                    let state = app.state::<Arc<Mutex<NetworkState>>>();
                                    let mut guard = state.lock().await;
                                    guard.last_status = Some(sys_status.clone());
                                }
                                let _ = app.emit("sys-status-update", sys_status);
                            }
                            Err(e) => {
                                log::warn!("Failed to parse system status: {}", e);
                            }
                        }
                    } else {
                        log::trace!("Ignored 0x0102 from non-connected device {}", addr);
                    }
                } else if frame.cmd == 0x0300 {
                    if from_connected {
                        // 限频：只解析并推送最新一帧，丢弃间隔内的旧帧
                        let due = last_preview_emit
                            .map(|t| {
                                let ms = PREVIEW_REFRESH_MS
                                    .load(Ordering::Relaxed)
                                    .clamp(PREVIEW_REFRESH_MIN_MS, PREVIEW_REFRESH_MAX_MS);
                                t.elapsed() >= Duration::from_millis(ms)
                            })
                            .unwrap_or(true);
                        if due {
                            last_preview_emit = Some(Instant::now());
                            match preview::PreviewFrame::parse(&frame.data) {
                                Ok(preview_frame) => {
                                    // 通过 IPC Channel 推送紧凑二进制（不再走 event/eval）
                                    let channel = {
                                        let state = app.state::<Arc<Mutex<NetworkState>>>();
                                        let guard = state.lock().await;
                                        guard.preview_channel.clone()
                                    };
                                    if let Some(ch) = channel {
                                        if let Err(e) = ch.send(preview_frame.to_binary()) {
                                            log::warn!("Failed to send preview data: {}", e);
                                        }
                                    }
                                }
                                Err(e) => {
                                    log::warn!("Failed to parse preview data: {}", e);
                                }
                            }
                        }
                    } else {
                        log::trace!("Ignored 0x0300 from non-connected device {}", addr);
                    }
                } else if frame.cmd == 0x0efe {
                    // 波长循环异常状态（event / 波长 / 未到位位图 / 保留）
                    if from_connected {
                        let _ = app.emit("motor-cycle-status", frame.data.clone());
                    }
                } else {
                    log::trace!("Received cmd 0x{:04x} from {}", frame.cmd, addr);
                }

                // 0x0100 和 0x0102 转发到 broadcast channel（0x0100 供 discover 使用；0x0102 仅已连接的）
                if frame.cmd == 0x0100 || (frame.cmd == 0x0102 && from_connected) || (frame.cmd != 0x0100 && frame.cmd != 0x0102 && frame.cmd != 0x0300) {
                    let _ = frame_tx.send((frame, addr));
                }
            }
            Err(e) => {
                log::warn!("UDP receive error: {}", e);
                tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            }
        }
    }
}

pub fn run() {
    env_logger::init();

    let config_path = config::config_path();
    let app_config = config::AppConfig::load_or_create(&config_path)
        .expect("Failed to load or create config.toml");
    log::info!("Using config file: {}", config_path.display());

    let (frame_tx, _) = broadcast::channel::<(crate::protocol::Frame, std::net::SocketAddr)>(256);
    let frame_tx_setup = frame_tx.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(commands::ConfigState(std::sync::RwLock::new(app_config)))
        .manage(commands::ReplayState::default())
        .manage(Arc::new(Mutex::new(NetworkState {
            network: None,
            connected_device: None,
            seq_counter: 0,
            preview_enabled: false,
            preview_channel: None,
            frame_tx: frame_tx.clone(),
            op_lock: Arc::new(tokio::sync::Mutex::new(())),
            last_status: None,
            ssd_lock: Arc::new(tokio::sync::Mutex::new(())),
            download_lock: Arc::new(tokio::sync::Mutex::new(())),
        })))
        .setup(move |app| {
            log::info!("UAV PC application started");

            // 启动后台 UDP 监听任务（唯一 socket 消费者）
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                background_udp_listener(handle, frame_tx_setup).await;
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::discover_devices,
            commands::query_sys_status,
            commands::send_ref_channel,
            commands::send_command,
            commands::set_trg_mode,
            commands::set_preview_refresh_ms,
            commands::laser_command,
            commands::motor_command,
            commands::motor_cycle_command,
            commands::passthrough_command,
            commands::load_temperature_history,
            commands::save_temperature_history,
            commands::get_temperature_config,
            commands::get_radar_config,
            commands::get_app_config,
            commands::get_local_endpoint,
            commands::get_config_path,
            commands::save_app_config,
            commands::resolve_device_config,
            commands::local_device_config_exists,
            commands::apply_device_config,
            commands::start_preview,
            commands::register_preview_channel,
            commands::unregister_preview_channel,
            commands::list_ssd_files,
            commands::set_ssd_store,
            commands::query_gps_files,
            commands::download_ssd_file,
            commands::cancel_ssd_download,
            commands::list_sd_files,
            commands::download_sd_file,
            commands::cancel_sd_download,
            commands::delete_sd_file,
            commands::delete_all_gps_files,
            commands::open_replay_file,
            commands::read_replay_frame,
            commands::close_replay_file,
            commands::build_point_cloud,
            nocodb::nocodb_columns,
            nocodb::nocodb_list,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
