//! UAV 采集卡命令行工具。
//!
//! 面向现场调试：查询状态、控制激光器/电机/采集参数、执行设备端命令。
//! 与 GUI 共用 `uav-device` 的协议实现，但使用独立进程与 UDP 端口。
//!
//! 退出码：0 成功 / 1 运行失败 / 2 参数错误 / 4 未发现设备 / 5 端口占用

use clap::{Parser, Subcommand};
use std::io::Write;
use std::path::PathBuf;
use uav_device::config::AppConfig;
use uav_device::session::{DeviceSession, LaserAction, MotorAction};
use uav_device::ssd::SSD_SECTOR_SIZE;
use uav_device::status::SystemStatus;

const EXIT_FAIL: i32 = 1;
const EXIT_NO_DEVICE: i32 = 4;
const EXIT_PORT_BUSY: i32 = 5;

/// `ssd erase` 固定擦除的扇区数（LBA 0~127）
const SSD_ERASE_SECTORS: u64 = 128;

#[derive(Parser)]
#[command(
    name = "uav",
    version,
    disable_help_subcommand = true,
    about = "UAV 采集卡命令行工具（现场调试用）",
    long_about = "UAV 采集卡命令行工具。\n\n直接通过 UDP 与采集卡通信：查询状态、控制激光器/电机/采集参数、执行设备端命令。\n与上位机 GUI 共用 config.toml 和同一套协议，但两者使用相同的本地端口，不能同时运行。",
    after_help = "\
设备地址：--ip > config.toml [basic].device_ip > 广播发现
          广播发现到多台设备时会全部列出，需用 --ip 指定其中一台

示例：
  uav discover                        搜索设备
  uav status                          读取一次状态
  uav status -w                       持续刷新（Ctrl-C 退出）
  uav --ip 192.168.1.10 status --json 输出 JSON
  uav laser status                    查询激光器
  uav laser open                      打开激光器（需确认）
  uav capture set --len 6000 --first-pos 100 --first-len 200
  uav sh \"df -h\"                      执行设备端命令

退出码：
  0 成功    1 运行失败    2 参数错误    4 未发现设备    5 端口占用
  运行失败时 stderr 会给出原因，RUST_LOG=debug 可查看通信日志"
)]
struct Cli {
    /// 设备 IP（缺省依次取 config.toml 的 device_ip、广播发现）
    #[arg(long, global = true, value_name = "IP")]
    ip: Option<String>,

    /// 配置文件路径（缺省为可执行文件同目录的 config.toml）
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    /// 输出 JSON（便于脚本解析；不支持与 status -w 同时使用）
    #[arg(long, global = true)]
    json: bool,

    /// 跳过危险操作确认（激光器开关/电流/重频、电机动作、采集启停）
    #[arg(long, short = 'y', global = true)]
    yes: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 广播搜索设备
    #[command(
        long_about = "广播搜索局域网内的采集卡。\n\n- 总是发送 UDP 广播，不受 config.toml 中 broadcast_search 影响\n- 指定 --ip 时不广播，直接回显该地址\n- 超时约 1.5 秒，未找到时退出码为 4",
        after_help = "示例：\n  uav discover\n  uav --ip 192.168.1.10 discover"
    )]
    Discover,

    /// 读取设备状态
    #[command(
        long_about = "读取一次设备状态：版本、运行时间、采集开关与参数、触发模式与频率、\n板载温度、电机转速、存储与 SATA、GPS、两段提取参数、状态位。\n\n查询后会自动关闭设备的状态推送，避免影响下次打开 GUI。",
        after_help = "示例：\n  uav status\n  uav status -w              持续刷新（Ctrl-C 退出）\n  uav --json status          输出完整 JSON（含所有 ADC/状态位字段）"
    )]
    Status {
        /// 持续刷新，Ctrl-C 退出
        #[arg(short, long)]
        watch: bool,
    },

    /// 激光器控制
    #[command(
        long_about = "激光器控制。仅支持 AA55 协议的 nanjing_20k / connet_20k，\n当前配置为其他类型时会直接拒绝。\n\n子命令：\n  status        查询实时状态（温度、电流、功率）\n  open          打开激光器\n  close         关闭激光器\n  mode <0|1>    0 内触发 / 1 外触发\n  current <mA>  设置电流，0~8000\n  freq <Hz>     设置重频，1~100000\n\n打开激光器后会自动重新下发电流（激光器关闭会把内部电流清零）。",
        after_help = "示例：\n  uav laser status\n  uav laser open\n  uav laser mode 1\n  uav laser current 4300\n  uav laser freq 20000"
    )]
    Laser {
        #[command(subcommand)]
        action: LaserCmd,
    },

    /// 电机控制
    #[command(
        long_about = "电机控制（0x0f00 透传 EPOS2）。\n\n子命令：\n  status          读取实际位置与速度\n  init            初始化（故障复位/关机/暂停/速度模式）\n  run <r/s>       以指定速度运行，0~3571\n  stop            停止\n  move <pos>      绝对定位，单位编码器步数\n  home [method]   开始回零，方法 0~35，默认 34\n  home-stop       停止回零\n\n所有动作都会改变设备状态，默认需要输入 y 确认。",
        after_help = "示例：\n  uav motor status\n  uav motor init\n  uav motor run 100\n  uav motor move 12345\n  uav motor home"
    )]
    Motor {
        #[command(subcommand)]
        action: MotorCmd,
    },

    /// 采集参数与采集开关
    #[command(
        long_about = "采集参数与采集开关。\n\n子命令：\n  show      读取设备当前参数\n  set       下发参数（可只指定其中几项）\n  start     开始采集（0x0300）\n  stop      停止采集（0x0300）\n\n参数含义：\n  --len         采样长度（点，1 点 = 1 ns）\n  --coe         抽样率\n  --first-pos   第一段起点\n  --first-len   第一段长度（0 表示不采集）\n  --second-pos  第二段搜索起点\n  --second-len  第二段长度（0 表示不采集）\n  --sum-level   和阈值\n  --min-level   值阈值",
        after_help = "示例：\n  uav capture show\n  uav capture set --len 6000 --coe 1000\n  uav capture set --first-pos 100 --first-len 200 \\\n                  --second-pos 400 --second-len 400 \\\n                  --sum-level 1000 --min-level 500\n  uav capture start\n  uav capture stop"
    )]
    Capture {
        #[command(subcommand)]
        action: CaptureCmd,
    },

    /// 设置信号采集模式
    #[command(
        long_about = "设置信号采集模式（0x0f03）。\n\n  inner     内触发：采集卡内部定时器产生触发\n  external  外触发：激光器同步信号触发\n  pin       窗口回波触发：PIN 通道阈值比较触发\n\npin 模式会先下发 config.toml [capture].pin_threshold 作为触发阈值。",
        after_help = "示例：\n  uav trigger inner\n  uav trigger external\n  uav trigger pin"
    )]
    Trigger {
        /// 触发方式：inner / external / pin
        #[arg(value_name = "MODE")]
        mode: String,
    },

    /// 列出设备端 GPS 数据文件
    #[command(
        long_about = "列出设备 SD 卡 GPS 目录下的文件。目录取自 config.toml [gps].dir。\n未插入 SD 卡时返回错误。",
        after_help = "示例：\n  uav gps\n  uav --json gps"
    )]
    Gps,

    /// SSD 文件与扇区操作
    #[command(
        long_about = "SSD 文件与扇区操作。\n\n不带子命令时逐槽扫描文件表，列出已存储的数据文件；\nread 子命令按扇区把原始数据保存为二进制文件；\nerase 子命令用 PIO 写命令把文件表开头固定 128 个扇区写成 0。",
        after_help = "示例：\n  uav ssd\n  uav --json ssd\n  uav ssd read 0 16\n  uav ssd read 8192 2048 -o first_mb.bin\n  uav ssd erase"
    )]
    Ssd {
        #[command(subcommand)]
        action: Option<SsdCmd>,
    },

    /// 执行设备端 shell 命令（0x0110）
    #[command(
        long_about = "通过 0x0110 在设备端执行 shell 命令，设备逐行返回输出。\n\n注意：\n- 单条命令最长等待 3 秒，超出会被截断\n- 每条命令都是新的 shell，cd 不会保留\n- 输出较大时建议加 | head 限制",
        after_help = "示例：\n  uav sh \"df -h\"\n  uav sh \"dmesg | tail -40\"\n  uav sh \"ps aux | head\"\n  uav sh \"cat /proc/loadavg\""
    )]
    Sh {
        /// 命令内容，例如 "df -h"
        #[arg(value_name = "CMD")]
        command: String,
    },
}

#[derive(Subcommand)]
enum LaserCmd {
    /// 查询实时状态
    Status,
    /// 打开激光器
    Open,
    /// 关闭激光器
    Close,
    /// 设置工作模式：0 内触发 / 1 外触发
    Mode {
        /// 0 内触发 / 1 外触发
        #[arg(value_name = "MODE")]
        value: u8,
    },
    /// 设置电流（mA）
    Current {
        /// 电流（mA），0~8000
        #[arg(value_name = "MA")]
        ma: u32,
    },
    /// 设置重频（Hz）
    Freq {
        /// 重频（Hz），1~100000
        #[arg(value_name = "HZ")]
        hz: u32,
    },
}

#[derive(Subcommand)]
enum MotorCmd {
    /// 读取实时位置与速度
    Status,
    /// 初始化
    Init,
    /// 以指定速度运行（r/s）
    Run {
        /// 目标速度（r/s），0~3571
        #[arg(value_name = "RPS")]
        speed: i32,
    },
    /// 停止
    Stop,
    /// 移动到绝对位置（编码器步数）
    Move {
        /// 目标位置（编码器步数）
        #[arg(value_name = "POS")]
        position: i32,
    },
    /// 开始回零，默认方法 34
    Home {
        /// 回零方法，0~35
        #[arg(value_name = "METHOD", default_value_t = 34)]
        method: i32,
    },
    /// 停止回零
    HomeStop,
}

#[derive(Subcommand)]
enum CaptureCmd {
    /// 读取设备当前采集参数
    Show,
    /// 下发采集参数（至少指定一项）
    #[command(after_help = "示例：\n  uav capture set --len 6000\n  uav capture set --first-pos 100 --first-len 200\n  uav capture set --sum-level 1000 --min-level 500")]
    Set {
        /// 采样长度（点，1 点 = 1 ns）
        #[arg(long, value_name = "N")]
        len: Option<u32>,
        /// 抽样率
        #[arg(long, value_name = "N")]
        coe: Option<u32>,
        /// 第一段起点
        #[arg(long, value_name = "N")]
        first_pos: Option<u32>,
        /// 第一段长度（0 表示不采集）
        #[arg(long, value_name = "N")]
        first_len: Option<u32>,
        /// 第二段搜索起点
        #[arg(long, value_name = "N")]
        second_pos: Option<u32>,
        /// 第二段长度（0 表示不采集）
        #[arg(long, value_name = "N")]
        second_len: Option<u32>,
        /// 和阈值
        #[arg(long, value_name = "N")]
        sum_level: Option<u32>,
        /// 值阈值
        #[arg(long, value_name = "N")]
        min_level: Option<u32>,
    },
    /// 开始采集
    Start,
    /// 停止采集
    Stop,
}

#[derive(Subcommand)]
enum SsdCmd {
    /// 读取扇区数据到文件
    #[command(
        long_about = "通过 TCP DMA（0x0401）读取设备 SSD 的连续扇区，按 512 字节/扇区原样保存为二进制文件。\n\nSTART 为起始扇区，COUNT 为扇区数量，例如 read 0 16 读取第 0~15 扇区。\n读取前会检查设备状态：正在存储或 SATA 未就绪时拒绝执行。\n分块大小取自 config.toml [ssd].chunk_mb（1/2/4 MB）。",
        after_help = "示例：\n  uav ssd read 0 16\n  uav ssd read 0 16 -o file_table.bin\n  uav ssd read 8192 2048 -o first_mb.bin --force"
    )]
    Read {
        /// 起始扇区
        #[arg(value_name = "START")]
        start: u64,
        /// 扇区数量（512 字节/扇区）
        #[arg(value_name = "COUNT")]
        count: u64,
        /// 输出文件；缺省为 ssd_lba<START>_<COUNT>s.bin
        #[arg(short, long, value_name = "FILE")]
        out: Option<PathBuf>,
        /// 覆盖已存在的输出文件
        #[arg(long)]
        force: bool,
    },
    /// 擦除文件表开头固定扇区（写 0）
    #[command(
        long_about = "通过 PIO 写命令（0x0402 + 0x0403）把 SSD 第 0~127 扇区（共 128 个扇区）写成 0。\n\n用于重新初始化文件表。操作不可恢复，需要输入 y 确认。\n设备正在存储或 SATA 未就绪时拒绝执行；逐扇区写入并读回校验，失败自动重试。",
        after_help = "示例：\n  uav ssd erase\n  uav -y ssd erase"
    )]
    Erase,
}

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    let cli = Cli::parse();
    match run(cli).await {
        Ok(()) => {}
        Err((code, msg)) => {
            eprintln!("错误: {msg}");
            std::process::exit(code);
        }
    }
}

async fn run(cli: Cli) -> Result<(), (i32, String)> {
    let config = load_config(cli.config.as_ref());
    let session = DeviceSession::bind(&config)
        .await
        .map_err(|e| (EXIT_PORT_BUSY, e))?;

    // discover 不需要目标设备
    if let Command::Discover = cli.command {
        // 显式指定 --ip 时不再广播；否则总是广播搜索，忽略 broadcast_search
        let devices = match cli.ip.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(ip) => vec![uav_device::session::DiscoveredDevice {
                ip: ip.to_string(),
                port: config.basic.remote_port,
            }],
            None => session
                .discover(true, "")
                .await
                .map_err(|e| (EXIT_FAIL, e))?,
        };
        if devices.is_empty() {
            return Err((EXIT_NO_DEVICE, "未发现设备".into()));
        }
        print_devices(&devices, cli.json);
        return Ok(());
    }

    let ip = resolve_ip(cli.ip, &config, &session).await?;
    let json = cli.json;

    match cli.command {
        Command::Discover => unreachable!(),
        Command::Status { watch } => {
            if watch {
                watch_status(&session, &ip, json).await
            } else {
                let status = session
                    .read_status(&ip, 3000)
                    .await
                    .map_err(|e| (EXIT_FAIL, e))?;
                print_status(&ip, &status, json);
                Ok(())
            }
        }
        Command::Laser { action } => {
            let laser_type = config.radar.laser_type.trim().to_string();
            if !matches!(laser_type.as_str(), "nanjing_20k" | "connet_20k") {
                return Err((
                    EXIT_FAIL,
                    format!(
                        "激光器类型 {laser_type:?} 暂不支持 CLI（仅支持 nanjing_20k / connet_20k）"
                    ),
                ));
            }

            let (action, danger, desc) = match action {
                LaserCmd::Status => (LaserAction::Status, false, "查询激光器状态"),
                LaserCmd::Open => (LaserAction::Open, true, "打开激光器"),
                LaserCmd::Close => (LaserAction::Close, true, "关闭激光器"),
                LaserCmd::Mode { value } => (LaserAction::Mode(value), true, "设置激光器模式"),
                LaserCmd::Current { ma } => (LaserAction::Current(ma), true, "设置激光器电流"),
                LaserCmd::Freq { hz } => (LaserAction::Freq(hz), true, "设置激光器重频"),
            };
            if danger {
                confirm(cli.yes, desc)?;
            }

            let status = session
                .laser(&ip, action)
                .await
                .map_err(|e| (EXIT_FAIL, e))?;
            match status {
                Some(s) => print_laser(&s, json),
                None => {
                    println!("{desc}：完成");
                    if matches!(action, LaserAction::Open) {
                        // 与 GUI 一致：开光后重新下发配置电流（关光会把内部电流清零）
                        let ma = config.laser.current_ma;
                        if ma > 0 {
                            session
                                .laser(&ip, LaserAction::Current(ma))
                                .await
                                .map_err(|e| (EXIT_FAIL, format!("重新下发电流失败: {e}")))?;
                            println!("已重新下发电流：{ma} mA");
                        }
                    }
                }
            }
            Ok(())
        }
        Command::Motor { action } => {
            let (action, danger, desc) = match action {
                MotorCmd::Status => (MotorAction::Read, false, "读取电机状态"),
                MotorCmd::Init => (MotorAction::Init, true, "初始化电机"),
                MotorCmd::Run { speed } => (MotorAction::Run(speed), true, "启动电机"),
                MotorCmd::Stop => (MotorAction::Stop, true, "停止电机"),
                MotorCmd::Move { position } => (MotorAction::MoveTo(position), true, "移动电机"),
                MotorCmd::Home { method } => (MotorAction::Home(method), true, "开始回零"),
                MotorCmd::HomeStop => (MotorAction::HomeStop, true, "停止回零"),
            };
            if danger {
                confirm(cli.yes, desc)?;
            }

            let state = session
                .motor(&ip, action)
                .await
                .map_err(|e| (EXIT_FAIL, e))?;
            match state {
                Some(s) => {
                    if json {
                        print_json(&s)?;
                    } else {
                        println!("位置     {}", s.position);
                        println!("速度     {:.3} r/s", s.velocity);
                    }
                }
                None => println!("{desc}：完成"),
            }
            Ok(())
        }
        Command::Capture { action } => match action {
            CaptureCmd::Show => {
                let status = session
                    .read_status(&ip, 3000)
                    .await
                    .map_err(|e| (EXIT_FAIL, e))?;
                if json {
                    print_json(&CaptureView::from(&status))?;
                } else {
                    print_capture(&status);
                }
                Ok(())
            }
            CaptureCmd::Set {
                len,
                coe,
                first_pos,
                first_len,
                second_pos,
                second_len,
                sum_level,
                min_level,
            } => {
                let mut sent = Vec::new();
                // 保持顺序：抽样率 → 长度 → 两段 → 阈值
                let mut params: Vec<(u16, &str, Option<u32>)> = vec![
                    (0x0301, "抽样率", coe),
                    (0x0304, "采样长度", len),
                    (0x0305, "第一段位置", first_pos),
                    (0x0306, "第一段长度", first_len),
                    (0x0307, "第二段位置", second_pos),
                    (0x0308, "第二段长度", second_len),
                    (0x0309, "和阈值", sum_level),
                    (0x0310, "值阈值", min_level),
                ];
                params.retain(|(_, _, v)| v.is_some());
                if params.is_empty() {
                    return Err((2, "至少指定一个参数".into()));
                }

                for (cmd, name, value) in params {
                    let value = value.unwrap();
                    session
                        .send_command(&ip, cmd, value.to_be_bytes().to_vec())
                        .await
                        .map_err(|e| (EXIT_FAIL, format!("{name}下发失败: {e}")))?;
                    sent.push(format!("{name}={value}"));
                }
                println!("已下发：{}", sent.join("，"));
                Ok(())
            }
            CaptureCmd::Start => {
                session
                    .send_command(&ip, 0x0300, 1u32.to_be_bytes().to_vec())
                    .await
                    .map_err(|e| (EXIT_FAIL, e))?;
                println!("开始采集");
                Ok(())
            }
            CaptureCmd::Stop => {
                session
                    .send_command(&ip, 0x0300, 0u32.to_be_bytes().to_vec())
                    .await
                    .map_err(|e| (EXIT_FAIL, e))?;
                println!("停止采集");
                Ok(())
            }
        },
        Command::Trigger { mode } => {
            let mode = match mode.as_str() {
                "inner" | "0" => 0,
                "external" | "1" => 1,
                "pin" | "2" => 2,
                other => return Err((2, format!("未知触发方式 {other:?}，可选 inner/external/pin"))),
            };
            session
                .set_trg_mode(&ip, mode, config.capture.pin_threshold)
                .await
                .map_err(|e| (EXIT_FAIL, e))?;
            println!("触发方式已设置为：{}", mode_name(mode));
            Ok(())
        }
        Command::Gps => {
            let command = format!(
                "if [ -d {dir} ]; then ls {dir}; else echo __UAV_GPS_NO_SD__; fi",
                dir = shell_quote(&config.gps.dir)
            );
            let lines = session
                .system_cmd(&ip, &command)
                .await
                .map_err(|e| (EXIT_FAIL, e))?;
            if lines.iter().any(|l| l == "__UAV_GPS_NO_SD__") {
                return Err((EXIT_FAIL, "设备未插入 SD 卡".into()));
            }
            if json {
                print_json(&lines)?;
            } else if lines.is_empty() {
                println!("无文件");
            } else {
                for line in lines {
                    println!("{line}");
                }
            }
            Ok(())
        }
        Command::Ssd { action } => match action {
            None => {
                let dir = session
                    .list_ssd_files(&ip)
                    .await
                    .map_err(|e| (EXIT_FAIL, e))?;
                if json {
                    print_json(&dir)?;
                    return Ok(());
                }
                if dir.files.is_empty() {
                    if dir.error.is_none() {
                        println!("无文件");
                    }
                } else {
                    println!(
                        "{}  {}  {}  {}  {}",
                        pad("槽位", 4),
                        pad("文件名", 32),
                        pad_left("起始扇区", 12),
                        pad_left("结束扇区", 12),
                        pad_left("大小", 10)
                    );
                    for f in &dir.files {
                        println!(
                            "{:>4}  {}  {:>12}  {:>12}  {:>10}",
                            f.slot,
                            pad(&f.name, 32),
                            f.start_lba,
                            f.end_lba,
                            format_size(f.size_bytes)
                        );
                    }
                    println!(
                        "\n共 {} 个文件，数据区末尾扇区 {}",
                        dir.files.len(),
                        dir.max_end_lba
                    );
                }

                if let Some(err) = &dir.error {
                    return Err((EXIT_FAIL, err.clone()));
                }
                Ok(())
            }
            Some(SsdCmd::Read {
                start,
                count,
                out,
                force,
            }) => {
                let chunk_sectors = ssd_chunk_sectors(config.ssd.chunk_mb)?;
                let path =
                    out.unwrap_or_else(|| PathBuf::from(default_ssd_dump_name(start, count)));
                if path.exists() && !force {
                    return Err((
                        EXIT_FAIL,
                        format!(
                            "输出文件已存在：{}（使用 --force 覆盖）",
                            path.display()
                        ),
                    ));
                }

                let part_path = part_path_for(&path);
                let mut file = std::fs::File::create(&part_path).map_err(|e| {
                    (
                        EXIT_FAIL,
                        format!("创建文件失败（{}）: {e}", part_path.display()),
                    )
                })?;

                let total_bytes = count.saturating_mul(SSD_SECTOR_SIZE);
                // 传输计时从第一块数据到达开始，排除设备状态查询与 TCP 建连时间
                let mut transfer_start: Option<std::time::Instant> = None;
                let mut last_report: Option<std::time::Instant> = None;

                let result = session
                    .read_ssd_range(&ip, start, count, chunk_sectors, |done, buf| {
                        file.write_all(buf)
                            .map_err(|e| format!("写入文件失败: {e}"))?;
                        let started =
                            *transfer_start.get_or_insert_with(std::time::Instant::now);
                        let done_bytes = done * SSD_SECTOR_SIZE + buf.len() as u64;
                        if last_report.map_or(true, |t| {
                            t.elapsed().as_millis() >= 200
                        }) || done_bytes >= total_bytes
                        {
                            let pct = if total_bytes > 0 {
                                done_bytes as f64 * 100.0 / total_bytes as f64
                            } else {
                                100.0
                            };
                            let secs = started.elapsed().as_secs_f64();
                            // 传输时间太短时速度没有参考意义，留空
                            let speed = if secs >= 0.05 {
                                format!("  {}", format_speed(done_bytes as f64 / secs))
                            } else {
                                String::new()
                            };
                            eprint!(
                                "\r进度 {:5.1}%  {} / {}{}",
                                pct,
                                format_size(done_bytes),
                                format_size(total_bytes),
                                speed
                            );
                            let _ = std::io::stderr().flush();
                            last_report = Some(std::time::Instant::now());
                        }
                        Ok(())
                    })
                    .await;
                eprintln!();

                match result {
                    Ok(_) => {
                        file.flush()
                            .map_err(|e| (EXIT_FAIL, format!("刷新文件失败: {e}")))?;
                        drop(file);
                        std::fs::rename(&part_path, &path).map_err(|e| {
                            (
                                EXIT_FAIL,
                                format!("重命名输出文件失败（{}）: {e}", path.display()),
                            )
                        })?;

                        let elapsed = transfer_start
                            .map(|t| t.elapsed().as_secs_f64())
                            .unwrap_or(0.0);
                        let last_lba = start.saturating_add(count).saturating_sub(1);
                        if json {
                            print_json(&serde_json::json!({
                                "path": path.display().to_string(),
                                "start_lba": start,
                                "count": count,
                                "bytes": total_bytes,
                                "elapsed_ms": (elapsed * 1000.0).round() as u64,
                            }))?;
                        } else {
                            println!(
                                "已保存 {} 字节（{} 扇区，LBA {}~{}）→ {}",
                                total_bytes,
                                count,
                                start,
                                last_lba,
                                path.display()
                            );
                        }
                        Ok(())
                    }
                    Err(e) => {
                        drop(file);
                        let _ = std::fs::remove_file(&part_path);
                        Err((EXIT_FAIL, e))
                    }
                }
            }
            Some(SsdCmd::Erase) => {
                confirm(cli.yes, "擦除 SSD 第 0~127 扇区（内容写 0）")?;
                let started = std::time::Instant::now();
                session
                    .erase_ssd_sectors(&ip, 0, SSD_ERASE_SECTORS)
                    .await
                    .map_err(|e| (EXIT_FAIL, e))?;
                let bytes = SSD_ERASE_SECTORS * SSD_SECTOR_SIZE;
                if json {
                    print_json(&serde_json::json!({
                        "start_lba": 0,
                        "count": SSD_ERASE_SECTORS,
                        "bytes": bytes,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                    }))?;
                } else {
                    println!(
                        "已擦除 {} 个扇区（LBA 0~{}），内容写为 0",
                        SSD_ERASE_SECTORS,
                        SSD_ERASE_SECTORS - 1
                    );
                }
                Ok(())
            }
        },
        Command::Sh { command } => {
            let lines = session
                .system_cmd(&ip, &command)
                .await
                .map_err(|e| (EXIT_FAIL, e))?;
            if json {
                print_json(&lines)?;
            } else {
                for line in lines {
                    println!("{line}");
                }
            }
            Ok(())
        }
    }
}

/// 状态轮询显示用（只保留关键字段）
#[derive(serde::Serialize)]
struct CaptureView {
    wave_len: u32,
    preview_coe: u32,
    first_pos: u32,
    first_len: u32,
    second_pos: u32,
    second_len: u32,
    sum_level: u32,
    min_level: u32,
}

impl From<&SystemStatus> for CaptureView {
    fn from(s: &SystemStatus) -> Self {
        Self {
            wave_len: s.wave_len,
            preview_coe: s.preview_coe,
            first_pos: s.first_pos,
            first_len: s.first_len,
            second_pos: s.second_pos,
            second_len: s.second_len,
            sum_level: s.sum_level,
            min_level: s.min_level,
        }
    }
}

fn load_config(path: Option<&PathBuf>) -> AppConfig {
    let path = path
        .cloned()
        .unwrap_or_else(|| uav_device::config::app_dir().join("config.toml"));
    // 与 GUI 一致：文件不存在时生成一份默认 config.toml，而不是只用内存默认值
    match AppConfig::load_or_create(&path) {
        Ok(cfg) => {
            log::info!("使用配置文件: {}", path.display());
            cfg
        }
        Err(e) => {
            eprintln!(
                "警告: 读取或创建 {} 失败，使用默认配置: {e}",
                path.display()
            );
            AppConfig::default()
        }
    }
}

async fn resolve_ip(
    cli_ip: Option<String>,
    config: &AppConfig,
    session: &DeviceSession,
) -> Result<String, (i32, String)> {
    if let Some(ip) = cli_ip.filter(|s| !s.trim().is_empty()) {
        return Ok(ip.trim().to_string());
    }
    if !config.basic.broadcast_search && !config.basic.device_ip.trim().is_empty() {
        return Ok(config.basic.device_ip.trim().to_string());
    }

    let devices = session
        .discover(true, "")
        .await
        .map_err(|e| (EXIT_FAIL, e))?;
    match devices.len() {
        0 => Err((EXIT_NO_DEVICE, "未发现设备，请用 --ip 指定".into())),
        1 => Ok(devices[0].ip.clone()),
        _ => {
            let list = devices
                .iter()
                .map(|d| format!("  {}", d.ip))
                .collect::<Vec<_>>()
                .join("\n");
            Err((
                EXIT_NO_DEVICE,
                format!("发现多台设备，请用 --ip 指定其中一台：\n{list}"),
            ))
        }
    }
}

async fn watch_status(
    session: &DeviceSession,
    ip: &str,
    json: bool,
) -> Result<(), (i32, String)> {
    if json {
        return Err((2, "--json 不支持与 --watch 同时使用".into()));
    }

    session
        .set_status_stream(ip, true)
        .await
        .map_err(|e| (EXIT_FAIL, e))?;
    let mut rx = session.subscribe();
    let target_ip = ip.trim().to_string();

    println!("正在监听 {ip} 的状态，Ctrl-C 退出");
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv()).await {
            Ok(Ok((frame, addr))) if frame.cmd == 0x0102 && addr.ip().to_string() == target_ip => {
                if let Ok(status) = SystemStatus::parse(&frame.data) {
                    // 回到顶部重绘，避免整屏刷屏
                    print!("\x1b[{}A", STATUS_LINES);
                    print_status(ip, &status, false);
                    let _ = std::io::stdout().flush();
                }
            }
            Ok(Ok(_)) => continue,
            Ok(Err(_)) => break,
            Err(_) => {
                eprintln!("超过 3 秒未收到状态，设备可能已断开");
                break;
            }
        }
    }
    Ok(())
}

const STATUS_LINES: usize = 11;

fn print_status(ip: &str, s: &SystemStatus, json: bool) {
    if json {
        let _ = print_json(s);
        return;
    }

    let uptime = format!(
        "{:02}:{:02}:{:02}",
        s.uptime / 3600,
        (s.uptime % 3600) / 60,
        s.uptime % 60
    );
    let gps = if s.gps_latitude == 0.0 && s.gps_longitude == 0.0 {
        "未定位".to_string()
    } else {
        format!(
            "{:.6}, {:.6}  高度 {:.1} m",
            s.gps_latitude, s.gps_longitude, s.gps_altitude
        )
    };

    println!("{} {}", pad("设备", 10), ip);
    println!(
        "{} PS {} / PL {}",
        pad("版本", 10),
        if s.ps_version.is_empty() { "-" } else { &s.ps_version },
        if s.pl_version.is_empty() { "-" } else { &s.pl_version }
    );
    println!("{} {}", pad("运行时间", 10), uptime);
    println!(
        "{} {}  抽样 {}  长度 {}",
        pad("采集", 10),
        on_off(s.preview_enable),
        s.preview_coe,
        s.wave_len
    );
    println!(
        "{} {}  {:.1} Hz  PPS {:.1} Hz",
        pad("触发", 10),
        mode_name(s.trg_mode),
        s.trg_cycle,
        s.pps_cycle
    );
    println!("{} {:.1} °C", pad("板载温度", 10), s.i2c_temp);
    println!("{} {:.1} RPM", pad("电机", 10), s.motor_speed);
    println!(
        "{} {}  SATA {}  {:.1} GB",
        pad("存储", 10),
        on_off(s.ssd_store_enable),
        if s.sata_dev_identify_done == 1 { "已连接" } else { "未连接" },
        s.sata_dev_tot_sec_num as f64 * 512.0 / 1024f64.powi(3)
    );
    println!("{} {}", pad("GPS", 10), gps);
    println!(
        "{} 第一段 {}+{}  第二段 {}+{}  阈值 {}/{}",
        pad("两段", 10),
        s.first_pos,
        s.first_len,
        s.second_pos,
        s.second_len,
        s.sum_level,
        s.min_level
    );
    println!(
        "{} 0x{:08x} 0x{:08x} 0x{:08x} 0x{:08x}",
        pad("状态位", 10),
        s.sys_status0,
        s.sys_status1,
        s.sys_status2,
        s.sys_status3
    );
}

fn print_capture(s: &SystemStatus) {
    println!("{} {}", pad("采样长度", 12), s.wave_len);
    println!("{} {}", pad("抽样率", 12), s.preview_coe);
    println!("{} {}", pad("第一段位置", 12), s.first_pos);
    println!("{} {}", pad("第一段长度", 12), s.first_len);
    println!("{} {}", pad("第二段位置", 12), s.second_pos);
    println!("{} {}", pad("第二段长度", 12), s.second_len);
    println!("{} {}", pad("和阈值", 12), s.sum_level);
    println!("{} {}", pad("值阈值", 12), s.min_level);
}

fn print_devices(devices: &[uav_device::session::DiscoveredDevice], json: bool) {
    if json {
        let _ = print_json(&devices);
        return;
    }
    println!("{:<16} {:<8}", "IP", "端口");
    for d in devices {
        println!("{:<16} {:<8}", d.ip, d.port);
    }
}

fn print_laser(s: &uav_device::nanjing_20k::LaserStatus, json: bool) {
    if json {
        let _ = print_json(s);
        return;
    }
    println!("{}{}", pad("开关", 10), if s.status == 0 { "关闭" } else { "开启" });
    println!("{}0x{:02x}", pad("错误码", 10), s.error_code);
    println!("{}{:.1} °C", pad("箱体温度", 10), s.box_temp);
    println!("{}{:.1} °C", pad("泵浦1温度", 10), s.pump1_temp);
    println!("{}{:.1} °C", pad("泵浦2温度", 10), s.pump2_temp);
    println!("{}{} mA", pad("泵浦1电流", 10), s.pump1_current);
    println!("{}{} mA", pad("泵浦2电流", 10), s.pump2_current);
    println!("{}{} mW", pad("输出功率", 10), s.export_power);
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<(), (i32, String)> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| (EXIT_FAIL, format!("JSON 序列化失败: {e}")))?;
    println!("{text}");
    Ok(())
}

fn confirm(yes: bool, action: &str) -> Result<(), (i32, String)> {
    if yes {
        return Ok(());
    }
    eprint!("即将{action}，确认？[y/N] ");
    let _ = std::io::stderr().flush();
    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .map_err(|e| (EXIT_FAIL, format!("读取确认失败: {e}")))?;
    if matches!(input.trim(), "y" | "Y" | "yes" | "YES") {
        Ok(())
    } else {
        Err((EXIT_FAIL, "已取消".into()))
    }
}

fn on_off(v: u32) -> &'static str {
    if v == 0 { "OFF" } else { "ON " }
}

fn mode_name(mode: u32) -> &'static str {
    match mode {
        0 => "内触发",
        1 => "外触发",
        2 => "PIN 触发",
        _ => "未知",
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 显示宽度（中文按 2 列计算）
fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| if (c as u32) >= 0x2e80 { 2 } else { 1 })
        .sum()
}

fn pad(s: &str, width: usize) -> String {
    let w = display_width(s);
    format!("{}{}", s, " ".repeat(width.saturating_sub(w)))
}

fn pad_left(s: &str, width: usize) -> String {
    let w = display_width(s);
    format!("{}{}", " ".repeat(width.saturating_sub(w)), s)
}

/// 字节数转换为易读大小
fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// 传输速度（字节/秒）转换为易读格式
fn format_speed(bytes_per_sec: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    if bytes_per_sec >= MB {
        format!("{:.1} MB/s", bytes_per_sec / MB)
    } else {
        format!("{:.1} KB/s", bytes_per_sec / KB)
    }
}

/// config.toml [ssd].chunk_mb 换算为单块扇区数
fn ssd_chunk_sectors(chunk_mb: u32) -> Result<u64, (i32, String)> {
    match chunk_mb {
        1 => Ok(2048),
        2 => Ok(4096),
        4 => Ok(8192),
        other => Err((
            2,
            format!("config.toml [ssd].chunk_mb 只能为 1、2 或 4，当前为 {other}"),
        )),
    }
}

/// 扇区导出的缺省文件名
fn default_ssd_dump_name(start: u64, count: u64) -> String {
    format!("ssd_lba{start}_{count}s.bin")
}

/// 下载过程中使用的临时文件路径
fn part_path_for(path: &std::path::Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}
