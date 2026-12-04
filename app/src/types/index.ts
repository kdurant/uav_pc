/** 发现的设备信息 */
export interface DiscoveredDevice {
    ip: string;
    port: number;
}

/** 系统状态（对应 Rust SystemStatus 结构体） */
export interface SystemStatus {
    device_sn: string;
    emmc_sn: string;
    device_type: string;
    device_id: string;
    uptime: number;
    ps_version: string;
    pl_version: string;
    i2c_temp: number;
    trg_cycle: number;
    pps_cycle: number;
    motor_speed: number;
    adc_ch0: number;
    adc_ch1: number;
    adc_ch2: number;
    adc_ch3: number;
    adc_ch4: number;
    adc_ch5: number;
    adc_ch6: number;
    adc_ch7: number;
    sys_status0: number;
    sys_status1: number;
    sys_status2: number;
    sys_status3: number;
    apd_gain: number;
    apd_temp_volt_cof: number;
    preview_enable: number;
    preview_coe: number;
    ref_channal: number;
    save_channal: number;
    wave_len: number;
    first_pos: number;
    first_len: number;
    second_pos: number;
    second_len: number;
    sum_level: number;
    min_level: number;
    pin_threshold: number;
    gps_store_enable: number;
    gps_week: number;
    gps_second: number;
    gps_latitude: number;
    gps_longitude: number;
    gps_altitude: number;
    gps_roll: number;
    gps_pitch: number;
    gps_azimuth: number;
    laser_freq: number;
    trg_mode: number;
    ssd_store_enable: number;
    app_cmd_done: number;
    sata_dev_diag_done: number;
    sata_dev_identify_done: number;
    sata_dev_tot_sec_num: number;
    sata_app_lba_next: number;
    max_write_time: number;
    preview_wr_cnt: number;
    preview_rd_cnt: number;
}

/** 单个通道的波形数据 */
export interface ChannelData {
    channel_id: number;
    seg0_start: number;
    seg0_len: number;
    seg0_data: number[];
    seg1_start: number;
    seg1_len: number;
    seg1_data: number[];
}

/** TCP 预览数据帧 */
export interface PreviewFrame {
    gps_week: number;
    gps_second: number;
    sub_time: number;
    azimuth: number;
    pitch: number;
    roll: number;
    latitude: number;
    longitude: number;
    altitude: number;
    encoder_bits: number;
    encoder_value: number;
    wave_channels: number;
    wave_length: number;
    channels: ChannelData[];
}

/** 雷达/激光器配置（对应 Rust RadarConfig） */
export interface RadarConfig {
    /** 上位机显示名称 */
    display_name: string;
    /** 激光器类型，用于选择通信协议 */
    laser_type: string;
    /** 自定义激光器信息（预留字段，当前不在界面显示） */
    laser_info: string;
}

/** 应用配置（对应 Rust AppConfig，字段与 config.toml 一一对应） */
export interface AppConfig {
    basic: {
        /** 本机绑定 IP */
        local_ip: string;
        /** 本机绑定端口 */
        local_port: number;
        /** 设备远端端口 */
        remote_port: number;
        /** 是否通过 UDP 广播搜索设备 */
        broadcast_search: boolean;
        /** broadcast_search = false 时使用的设备 IP */
        device_ip: string;
    };
    radar: RadarConfig;
    capture: {
        preview_coe: number;
        ref_channal: number;
        save_channal: number;
        wave_len: number;
        first_pos: number;
        first_len: number;
        second_pos: number;
        second_len: number;
        sum_value: number;
        max_value: number;
        pin_threshold: number;
    };
    gps: {
        /** 设备端 GPS 数据目录 */
        dir: string;
    };
    ssd: {
        /** TCP 下载分块大小（MB），仅支持 1/2/4 */
        chunk_mb: number;
    };
    temperature: {
        /** 历史文件最多保存点数 */
        save_points: number;
        /** 曲线最多显示点数 */
        display_points: number;
    };
    laser: {
        /** 激光器电流（mA） */
        current_ma: number;
        /** 触发/重频（Hz） */
        freq_hz: number;
    };
    motor: {
        /** 转速（rpm） */
        speed_rpm: number;
    };
    gain: {
        /** PMT0 电压（V） */
        pmt0: number;
        /** PMT1 电压（V） */
        pmt1: number;
        /** PMT2 电压（V） */
        pmt2: number;
        /** APD 高压（V） */
        apd: number;
    };
}

/** 保存配置的结果（对应 Rust SaveConfigResult） */
export interface SaveConfigResult {
    /** true：本机 IP / 端口发生变化，需要重启上位机后重新绑定 */
    restart_required: boolean;
}

/** 开始 SSD 存储时分配的地址信息（对应 Rust SsdStoreStarted） */
export interface SsdStoreStarted {
    filename: string;
    slot: number;
    name_lba: number;
    start_lba: number;
    start_byte: number;
}

/** 激光器实时状态（对应 Rust LaserStatus） */
export interface LaserStatus {
    /** 开关状态：0 关闭，其它为开启 */
    status: number;
    error_code: number;
    /** 箱体温度（℃） */
    box_temp: number;
    /** 泵浦激光器 1 温度（℃） */
    pump1_temp: number;
    /** 泵浦激光器 2 温度（℃） */
    pump2_temp: number;
    /** 泵浦激光器 1 电流（mA） */
    pump1_current: number;
    /** 泵浦激光器 2 电流（mA） */
    pump2_current: number;
    /** 输出功率（mW） */
    export_power: number;

    // ===== 5kHz 激光器扩展字段 =====
    laser_number?: number | null;
    freq_detected_hz?: number | null;
    freq_set_hz?: number | null;
    pulse_width_us?: number | null;
    ld_current_ma?: number | null;
    temp1_c?: number | null;
    temp2_c?: number | null;
    /** 振荡级 LD 温控实际温度（℃，0x3C 帧） */
    ld_temp_c?: number | null;
    /** 倍频晶体温控实际温度（℃，0x3D 帧） */
    shg_temp_c?: number | null;
    /** 振荡级 LD 温控错误位：bit0 过温，bit1 过低 */
    ld_temp_error?: number | null;
    /** 倍频晶体温控错误位：bit0 过温，bit1 过低 */
    shg_temp_error?: number | null;
    q_delay_us?: number | null;
    work_time_s?: number | null;
    status_flags?: number | null;
    error_flags?: number | null;

    // ===== Connet 20k 扩展信息 =====
    /** 基本信息（0xD1） */
    basic?: LaserBasicInfo | null;
    /** 实时信息（0xD3，含义由 0xD2 定义） */
    realtime?: LaserRealtimeItem[];
}

/** 激光器基本信息（0xD1） */
export interface LaserBasicInfo {
    project_no: string;
    hw_version: string;
    sw_version: string;
    sn: string;
    power_unit: string;
    power_max: number;
    power_set_mode: string;
    product_class: string;
    seed_temp_min: number;
    seed_temp_max: number;
}

/** 激光器实时信息项 */
export interface LaserRealtimeItem {
    label: string;
    value: string;
}

/** 电机实时状态（对应 Rust MotorState） */export interface MotorState {
    /** 实际位置（编码器步数） */
    position: number;
    /** 实际速度（r/s） */
    velocity: number;
}

/** 历史温度采样点 */
export interface TemperaturePoint {
    /** 采样时间戳（ms） */
    time: number;
    /** 温度（℃） */
    temp: number;
}

/** 温度历史配置 */
export interface TemperatureConfig {
    /** 历史文件最多保存的点数 */
    save_points: number;
    /** 曲线最多显示的点数 */
    display_points: number;
}

/** SSD 已存储文件（对应 Rust SsdFile） */
export interface SsdFile {
    name: string;
    /** 起始地址（单位：扇区，512 字节） */
    start: number;
    /** 结束地址（单位：扇区，512 字节） */
    end: number;
    /** 文件大小（字节） */
    size: number;
}

/** SSD 文件表中不完整的条目（有文件名但地址无效/缺失） */
export interface SsdIncomplete {
    /** 文件表槽位（0 起） */
    slot: number;
    name: string;
    /** 起始地址（无效时为填充值） */
    start: number;
    /** 结束地址（无效时为填充值） */
    end: number;
    /** 无效原因 */
    reason: string;
}

/** SSD 文件表扫描结果 */
export interface SsdDirectoryInfo {
    /** 有效文件列表 */
    files: SsdFile[];
    /** 数据区已分配到的末尾扇区（设备下一个文件从这里开始写） */
    maxEnd: number;
    /** 实际读取的文件表槽位数 */
    scannedSlots: number;
    /** 正常结束时遇到的空槽 */
    emptySlot: number | null;
    /** 是否扫描完整个文件表 */
    reachedEnd: boolean;
    /** 异常中止原因；null 表示正常结束 */
    error: string | null;
    /** 导致异常中止的条目 */
    incomplete: SsdIncomplete | null;
}

/** SD 卡 GPS 文件（SFTP） */
export interface SdFile {
    name: string;
    /** 文件大小（字节） */
    size: number;
    /** Unix 时间戳（秒） */
    mtime: number;
}

/** SSD 下载进度（对应 Rust SsdDownloadProgress） */
export interface SsdDownloadProgress {
    /** 已传输字节数 */
    transferred: number;
    /** 文件总字节数 */
    total: number;
    /** 0~100 */
    percent: number;
    /** 实时速度（字节/秒） */
    speed_bps: number;
    /** 当前分块大小（MB） */
    chunk_mb: number;
}

/** 前端下载状态 */
export interface SsdDownloadState extends SsdDownloadProgress {
    /** 正在下载的文件名 */
    name: string;
    /** 用户已点击取消，等待当前块结束 */
    cancelling: boolean;
}

/** 连接状态 */
export enum ConnectionState {
    Disconnected = "disconnected",
    Searching = "searching",
    /** 已下发查询命令，等待第一帧设备状态 */
    Connecting = "connecting",
    Connected = "connected",
}

/** 离线回放文件摘要（对应 Rust ReplayInfo） */
export interface ReplayInfo {
    /** 文件路径 */
    path: string;
    /** 文件字节数 */
    file_size: number;
    /** 可完整解析的帧数 */
    frame_count: number;
    /** GPS 周（取首帧） */
    gps_week: number;
    /** 首帧 GPS 周内秒 */
    first_gps_second: number;
    /** 末帧 GPS 周内秒 */
    last_gps_second: number;
    /** 文件末尾未能解析的字节数（损坏或未写完），0 表示完整 */
    skipped_bytes: number;
}

/** 设备配置差异项（本地 vs 服务器） */
export interface ConfigDiffItem {
    label: string;
    local: string;
    remote: string;
}
export interface ReplayGps {
    /** 当前帧号（0 基） */
    frameIndex: number;
    /** 总帧数 */
    frameCount: number;
    gpsWeek: number;
    gpsSecond: number;
    /** 细分时间（100ns 单位） */
    subTime: number;
    latitude: number;
    longitude: number;
    altitude: number;
    azimuth: number;
    pitch: number;
    roll: number;
}

/** NocoDB 表字段（动态表单） */
export interface NocoColumn {
    /** 列标题，同时作为写入记录的 key */
    title: string;
    /** NocoDB 字段类型：SingleLineText / LongText / Number / SingleSelect ... */
    uidt: string;
    /** 是否必填 */
    required: boolean;
    /** 单选/多选可选值 */
    options: string[];
    /** 关联字段指向的表 ID（仅 LinkToAnotherRecord 有值） */
    relatedTableId?: string | null;
}

/** 一条设备档案（NocoDB 行） */
export interface NocoRecord {
    /** NocoDB 行 ID */
    id: number;
    /** 各字段值（已剔除系统列） */
    values: Record<string, unknown>;
    /** 最后更新时间 */
    updatedAt: string | null;
}
