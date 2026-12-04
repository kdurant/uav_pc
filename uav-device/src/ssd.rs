//! SSD 文件表读取（PIO 扇区读，命令 0x0400）与扇区导出（DMA，命令 0x0401）
//!
//! 文件表布局与设备端一致：
//! - 第 `2i` 扇区：文件名（前 32 字节，0x00 填充）
//! - 第 `2i+1` 扇区：起始/结束扇区（各 8 字节大端）
//! 数据区从 `SSD_DATA_START` 开始，文件表最多 `SSD_MAX_FILES` 条。

use crate::session::{DeviceSession, STATUS_TIMEOUT_MS};
use serde::Serialize;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

/// 扇区大小
pub const SSD_SECTOR_SIZE: u64 = 512;
/// 文件表最大条目数
pub const SSD_MAX_FILES: usize = 1024;
/// 连续空槽位达到该数量后停止扫描
pub const SSD_EMPTY_STOP: usize = 16;
/// 数据区起始扇区（其前为文件表）
pub const SSD_DATA_START: u64 = 8192;
/// 文件表占用的扇区数（每条记录 2 个扇区）
pub const SSD_TABLE_SECTORS: u64 = SSD_MAX_FILES as u64 * 2;

const CMD_SSD_SECTOR_READ: u16 = 0x0400;
const SSD_READ_TIMEOUT_MS: u64 = 800;
const SSD_READ_RETRIES: usize = 3;

/// PIO 写扇区：0x0402 设置起始 LBA，0x0403 写入 512 字节
const CMD_APP_START_LBA: u16 = 0x0402;
const CMD_SSD_SECTOR_WRITE: u16 = 0x0403;
/// 单扇区擦除后的等待时间，避免连续命令压满设备端 FIFO
const ERASE_SETTLE_MS: u64 = 20;
const ERASE_RETRIES: usize = 3;

/// TCP DMA 读取（0x0401）
const CMD_SSD_DMA_READ: u16 = 0x0401;
const DMA_MODE_TCP: u8 = 0x01;
/// 单次 DMA 命令携带的扇区数上限（1MB），更大的块由 SATA 核分多次搬运
const DMA_MAX_ONCE_SECTORS: u64 = 2048;
/// TCP 连接后等待设备 accept 的时间
const DMA_CONNECT_WAIT_MS: u64 = 300;
/// 单块 TCP 读取超时
const DMA_CHUNK_TIMEOUT: Duration = Duration::from_secs(10);
const DMA_RETRIES: usize = 3;
const DMA_RETRY_DELAY_MS: u64 = 200;

/// SSD 文件表中的一条有效记录
#[derive(Debug, Clone, Serialize)]
pub struct SsdFile {
    /// 文件表槽位（0 起）
    pub slot: usize,
    pub name: String,
    /// 数据起始扇区
    pub start_lba: u64,
    /// 数据结束扇区（不含）
    pub end_lba: u64,
    /// 文件大小（字节）
    pub size_bytes: u64,
}

/// 有文件名但起止地址无效/缺失的文件表条目
#[derive(Debug, Clone, Serialize)]
pub struct SsdIncomplete {
    pub slot: usize,
    pub name: String,
    pub start_lba: u64,
    pub end_lba: u64,
    /// 面向用户的无效原因
    pub reason: String,
}

/// SSD 文件表扫描结果
#[derive(Debug, Clone, Serialize)]
pub struct SsdDirectory {
    pub files: Vec<SsdFile>,
    /// 数据区已分配到的末尾扇区（下一个文件从这里开始写）
    pub max_end_lba: u64,
    /// 实际读取的文件表槽位数（含中止的那个槽）
    pub scanned_slots: usize,
    /// 第一个空闲槽位（正常结束时遇到的空槽）
    pub first_free_slot: Option<usize>,
    /// 正常结束时遇到的空槽；扫描到表尾时为 None
    pub empty_slot: Option<usize>,
    /// 异常中止原因；None 表示正常结束
    pub error: Option<String>,
    /// 导致异常中止的条目（有文件名但地址无效/缺失）
    pub incomplete: Option<SsdIncomplete>,
    /// 是否扫描完整个文件表（1024 槽）
    pub reached_end: bool,
}

/// 解析名称扇区：前 32 字节为 ASCII 文件名，遇 0x00 结束
///
/// 全填充字节或含不可打印字符时视为空槽位。
pub fn parse_ssd_name(sector: &[u8]) -> String {
    let raw = &sector[..32.min(sector.len())];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let name = &raw[..end];
    if name.is_empty() || !name.iter().all(|&b| (0x20..0x7f).contains(&b)) {
        return String::new();
    }
    String::from_utf8_lossy(name).trim().to_string()
}

/// 解析地址扇区：前 16 字节为起止扇区（各 8 字节大端）
fn parse_ssd_range(sector: &[u8]) -> Option<(u64, u64)> {
    if sector.len() < 16 {
        return None;
    }
    let start = u64::from_be_bytes(sector[0..8].try_into().ok()?);
    let end = u64::from_be_bytes(sector[8..16].try_into().ok()?);
    Some((start, end))
}

impl DeviceSession {
    /// 读取一个 SSD 扇区（失败自动重试）
    pub async fn read_ssd_sector(&self, ip: &str, lba: u64) -> Result<[u8; 512], String> {
        let target = self.target(ip)?;
        let mut last_err = String::new();
        for _ in 0..SSD_READ_RETRIES {
            match self
                .request(
                    target,
                    CMD_SSD_SECTOR_READ,
                    lba.to_be_bytes().to_vec(),
                    SSD_READ_TIMEOUT_MS,
                )
                .await
            {
                Ok(data) if data.len() == SSD_SECTOR_SIZE as usize => {
                    let mut sector = [0u8; 512];
                    sector.copy_from_slice(&data);
                    return Ok(sector);
                }
                Ok(data) if data == [0xff; 4] => {
                    return Err(format!(
                        "设备拒绝读取扇区 {lba}（可能正在存储或 SATA 未就绪）"
                    ));
                }
                Ok(data) => last_err = format!("扇区 {lba} 应答长度异常: {}", data.len()),
                Err(e) => last_err = e,
            }
        }
        Err(format!("读取扇区 {lba} 失败: {last_err}"))
    }

    /// 通过 PIO 写命令把连续扇区写成全 0
    ///
    /// 每个扇区发送 `0x0402(起始 LBA)` + `0x0403(512 字节全 0)`，等待设备完成
    /// 后立即读回校验；失败自动重试。命令不能连续灌入，否则设备端命令 FIFO /
    /// UDP 队列会丢命令，所以逐扇区节流。用于重新初始化文件表。
    pub async fn erase_ssd_sectors(
        &self,
        ip: &str,
        start_lba: u64,
        count: u64,
    ) -> Result<(), String> {
        if count == 0 {
            return Err("擦除扇区数量必须大于 0".into());
        }
        let end = start_lba
            .checked_add(count)
            .ok_or_else(|| "扇区范围溢出".to_string())?;

        // 存储中 PIO 命令会被屏蔽，必须先检查状态，避免"假擦除"
        let status = self.read_status(ip, STATUS_TIMEOUT_MS).await?;
        if status.ssd_store_enable == 1 {
            return Err("设备正在存储，请先停止存储后再擦除".into());
        }
        if status.sata_dev_identify_done != 1 {
            return Err("SATA 未就绪，无法擦除".into());
        }
        if status.sata_dev_tot_sec_num > 0 && end > status.sata_dev_tot_sec_num {
            return Err(format!(
                "擦除范围 {start_lba}..{end} 超出硬盘容量（共 {} 扇区）",
                status.sata_dev_tot_sec_num
            ));
        }

        let zeros = vec![0u8; SSD_SECTOR_SIZE as usize];
        for lba in start_lba..end {
            let mut ok = false;
            for attempt in 1..=ERASE_RETRIES {
                self.send_command(ip, CMD_APP_START_LBA, lba.to_be_bytes().to_vec())
                    .await?;
                self.send_command(ip, CMD_SSD_SECTOR_WRITE, zeros.clone())
                    .await?;

                // 给设备留出执行时间，避免命令 FIFO 被连续命令灌满后丢命令
                tokio::time::sleep(Duration::from_millis(ERASE_SETTLE_MS)).await;

                let sector = self
                    .read_ssd_sector(ip, lba)
                    .await
                    .map_err(|e| format!("擦除后校验失败（扇区 {lba}）: {e}"))?;
                if sector.iter().all(|&b| b == 0) {
                    ok = true;
                    break;
                }
                log::warn!(
                    "擦除扇区 {lba} 第 {attempt} 次校验未通过，重试"
                );
            }
            if !ok {
                return Err(format!(
                    "擦除扇区 {lba} 失败：重试 {ERASE_RETRIES} 次后仍非全 0"
                ));
            }
        }

        Ok(())
    }

    /// 逐槽扫描 SSD 文件表（每次读 1 个槽位的 2 个扇区）
    ///
    /// - `stop_on_anomaly = true`：遇到有文件名但地址无效/缺失、或名称扇区格式
    ///   异常时立即中止，并在 `error` 中返回原因（用于列表检索）
    /// - `stop_on_anomaly = false`：跳过不完整条目继续查找空闲槽位（用于开始存储）
    ///
    /// 遇到空白槽位（全 0 或 0xFF/0xEE/0xDD 等填充）视为文件表结束。
    pub async fn scan_ssd_directory(
        &self,
        ip: &str,
        stop_on_anomaly: bool,
    ) -> Result<SsdDirectory, String> {
        let mut dir = SsdDirectory {
            files: Vec::new(),
            max_end_lba: SSD_DATA_START,
            scanned_slots: 0,
            first_free_slot: None,
            empty_slot: None,
            error: None,
            incomplete: None,
            reached_end: false,
        };

        for slot in 0..SSD_MAX_FILES {
            let name_sector = self
                .read_ssd_sector(ip, (2 * slot) as u64)
                .await
                .map_err(|e| format!("读取槽位 {slot} 名称扇区失败: {e}"))?;
            dir.scanned_slots = slot + 1;

            if parse_ssd_name(&name_sector).is_empty() {
                match parse_ssd_slot(slot, &name_sector, None) {
                    SsdSlot::Empty => {
                        dir.first_free_slot = Some(slot);
                        dir.empty_slot = Some(slot);
                        return Ok(dir);
                    }
                    SsdSlot::Corrupt(reason) => {
                        if stop_on_anomaly {
                            dir.error = Some(format!("{reason}；已停止扫描"));
                            return Ok(dir);
                        }
                        // 存储模式下该槽位可直接被新文件名覆盖
                        dir.first_free_slot = Some(slot);
                        dir.empty_slot = Some(slot);
                        return Ok(dir);
                    }
                    _ => unreachable!(),
                }
            }

            let addr_sector = self
                .read_ssd_sector(ip, (2 * slot + 1) as u64)
                .await
                .map_err(|e| format!("读取槽位 {slot} 地址扇区失败: {e}"))?;

            match parse_ssd_slot(slot, &name_sector, Some(&addr_sector)) {
                SsdSlot::File(file) => {
                    dir.max_end_lba = dir.max_end_lba.max(file.end_lba);
                    dir.files.push(file);
                }
                SsdSlot::Incomplete(entry) => {
                    // 非填充的真实起始地址仍可能占用了数据区，避免新文件覆盖
                    if entry.start_lba >= SSD_DATA_START && !entry.reason.contains("填充") {
                        dir.max_end_lba = dir.max_end_lba.max(entry.start_lba);
                    }
                    if stop_on_anomaly {
                        dir.error = Some(format!(
                            "槽位 {} 文件信息不完整：{}，{}；已停止扫描",
                            entry.slot, entry.name, entry.reason
                        ));
                        dir.incomplete = Some(entry);
                        return Ok(dir);
                    }
                    // 存储模式：跳过不完整条目，继续查找空闲槽位
                    log::warn!(
                        "SSD 槽位 {} 文件信息不完整（{}），已跳过",
                        entry.slot,
                        entry.reason
                    );
                }
                SsdSlot::Corrupt(reason) => {
                    if stop_on_anomaly {
                        dir.error = Some(format!("{reason}；已停止扫描"));
                        return Ok(dir);
                    }
                    dir.first_free_slot = Some(slot);
                    dir.empty_slot = Some(slot);
                    return Ok(dir);
                }
                SsdSlot::Empty => unreachable!(),
            }
        }

        dir.reached_end = true;
        Ok(dir)
    }

    /// 检索文件表：遇到异常条目立即中止并返回原因
    pub async fn list_ssd_files(&self, ip: &str) -> Result<SsdDirectory, String> {
        self.scan_ssd_directory(ip, true).await
    }

    /// 开始存储前查找空闲槽位：跳过不完整条目，继续扫描到空槽
    pub async fn scan_ssd_for_store(&self, ip: &str) -> Result<SsdDirectory, String> {
        self.scan_ssd_directory(ip, false).await
    }

    /// 通过 TCP DMA（0x0401）读取连续扇区，按块回调原始数据
    ///
    /// `chunk_sectors` 为单块扇区数（建议按 config.toml `[ssd].chunk_mb` 换算，
    /// 1MB = 2048 扇区）。回调参数为 `(已读扇区数, 本块数据)`，数据为 512 字节/
    /// 扇区的原始字节，按 LBA 升序拼接即为完整镜像。
    ///
    /// 读取前会先查询一次设备状态：存储中或 SATA 未就绪时直接返回错误。
    pub async fn read_ssd_range<F>(
        &self,
        ip: &str,
        start_lba: u64,
        total_sectors: u64,
        chunk_sectors: u64,
        mut on_chunk: F,
    ) -> Result<u64, String>
    where
        F: FnMut(u64, &[u8]) -> Result<(), String>,
    {
        if chunk_sectors == 0 {
            return Err("单块扇区数必须大于 0".into());
        }
        // 先做与设备无关的校验（数量为 0 / 溢出），避免无谓的状态查询
        validate_ssd_range(start_lba, total_sectors, 0)?;

        let status = self.read_status(ip, STATUS_TIMEOUT_MS).await?;
        if status.ssd_store_enable == 1 {
            return Err("设备正在存储，请先停止存储再读取".into());
        }
        if status.sata_dev_identify_done != 1 {
            return Err("SATA 未就绪，无法读取 SSD".into());
        }
        validate_ssd_range(start_lba, total_sectors, status.sata_dev_tot_sec_num)?;

        let target = self.target(ip)?;
        let mut stream: Option<TcpStream> = None;
        let mut done: u64 = 0;

        while done < total_sectors {
            let sectors = (total_sectors - done).min(chunk_sectors);
            let lba = start_lba + done;
            let mut buf = vec![0u8; (sectors * SSD_SECTOR_SIZE) as usize];
            let mut attempt = 0usize;

            loop {
                attempt += 1;
                if stream.is_none() {
                    let s = TcpStream::connect((target.ip(), target.port()))
                        .await
                        .map_err(|e| {
                            format!(
                                "TCP 连接 {}:{} 失败: {e}",
                                target.ip(),
                                target.port()
                            )
                        })?;
                    let _ = s.set_nodelay(true);
                    tokio::time::sleep(Duration::from_millis(DMA_CONNECT_WAIT_MS)).await;
                    stream = Some(s);
                }

                let mut data = Vec::with_capacity(19);
                data.extend_from_slice(&lba.to_be_bytes());
                data.extend_from_slice(&sectors.to_be_bytes());
                data.extend_from_slice(
                    &(sectors.min(DMA_MAX_ONCE_SECTORS) as u16).to_be_bytes(),
                );
                data.push(DMA_MODE_TCP);
                self.send_command(ip, CMD_SSD_DMA_READ, data).await?;

                let read = tokio::time::timeout(
                    DMA_CHUNK_TIMEOUT,
                    stream.as_mut().unwrap().read_exact(&mut buf),
                )
                .await;

                match read {
                    Ok(Ok(_)) => break,
                    Ok(Err(e)) => log::warn!("读取扇区 {lba} 失败（第 {attempt} 次）: {e}"),
                    Err(_) => log::warn!("读取扇区 {lba} 超时（第 {attempt} 次）"),
                }

                // 连接上可能残留半包数据，重连后从同一扇区重读
                stream = None;
                if attempt >= DMA_RETRIES {
                    return Err(format!(
                        "读取扇区 {lba} 失败（已重试 {attempt} 次）"
                    ));
                }
                tokio::time::sleep(Duration::from_millis(DMA_RETRY_DELAY_MS)).await;
            }

            on_chunk(done, &buf)?;
            done += sectors;
        }

        Ok(done)
    }
}

/// 校验扇区范围：数量非 0、不溢出、不超过设备容量（容量为 0 时不检查）
fn validate_ssd_range(
    start_lba: u64,
    total_sectors: u64,
    device_sectors: u64,
) -> Result<(), String> {
    if total_sectors == 0 {
        return Err("读取扇区数量必须大于 0".into());
    }
    let end = start_lba
        .checked_add(total_sectors)
        .ok_or_else(|| "扇区范围溢出".to_string())?;
    if device_sectors > 0 && end > device_sectors {
        return Err(format!(
            "扇区范围 {start_lba}..{end} 超出硬盘容量（共 {device_sectors} 扇区）"
        ));
    }
    Ok(())
}

/// 名称扇区为空时的填充类型
enum UnusedSlot {
    Zero,
    Fill,
    Other,
}

fn classify_unused_slot(sector: &[u8]) -> UnusedSlot {
    let head = &sector[..32.min(sector.len())];
    if head.iter().all(|&b| b == 0) {
        return UnusedSlot::Zero;
    }
    if let Some(&first) = head.first() {
        if head.iter().all(|&b| b == first) {
            return UnusedSlot::Fill;
        }
    }
    UnusedSlot::Other
}

fn is_fill_bytes(bytes: &[u8], value: u8) -> bool {
    bytes.iter().all(|&b| b == value)
}

/// 单个文件表槽位的解析结果
pub enum SsdSlot {
    /// 空白槽位：文件表结束
    Empty,
    /// 有效文件
    File(SsdFile),
    /// 有文件名但起止地址无效/缺失
    Incomplete(SsdIncomplete),
    /// 名称扇区格式异常（非空、非填充、非可打印文件名）
    Corrupt(String),
}

/// 解析一个文件表槽位（名称扇区必有，地址扇区仅在名称有效时提供）
pub fn parse_ssd_slot(slot: usize, name_sector: &[u8], addr_sector: Option<&[u8]>) -> SsdSlot {
    let name = parse_ssd_name(name_sector);
    if name.is_empty() {
        return match classify_unused_slot(name_sector) {
            UnusedSlot::Zero | UnusedSlot::Fill => SsdSlot::Empty,
            UnusedSlot::Other => SsdSlot::Corrupt(format!(
                "槽位 {slot} 名称扇区格式异常（非空且非填充数据）"
            )),
        };
    }

    let Some(addr_sector) = addr_sector else {
        return SsdSlot::Incomplete(SsdIncomplete {
            slot,
            name,
            start_lba: 0,
            end_lba: 0,
            reason: "缺少起止地址扇区".to_string(),
        });
    };

    let (start, end) = parse_ssd_range(addr_sector).unwrap_or((0, 0));
    if start >= SSD_DATA_START && end > start {
        return SsdSlot::File(SsdFile {
            slot,
            name,
            start_lba: start,
            end_lba: end,
            size_bytes: (end - start) * SSD_SECTOR_SIZE,
        });
    }

    let addr_head = &addr_sector[..16.min(addr_sector.len())];
    let reason = if start == 0 && end == 0 {
        "起止地址全 0（文件信息未写入）".to_string()
    } else if is_fill_bytes(addr_head, 0xEE) {
        "起止地址为 0xEE 填充（文件信息未写入）".to_string()
    } else if is_fill_bytes(addr_head, 0xDD) {
        "起止地址为 0xDD 填充（文件信息未写入）".to_string()
    } else if start < SSD_DATA_START {
        format!("起始扇区 {start} 位于文件表区（应 >= {SSD_DATA_START}）")
    } else if end <= start {
        format!("结束地址无效（start={start}, end={end}）")
    } else {
        format!("地址无效（start={start}, end={end}）")
    };

    SsdSlot::Incomplete(SsdIncomplete {
        slot,
        name,
        start_lba: start,
        end_lba: end,
        reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name_sector(name: &str) -> [u8; 512] {
        let mut sector = [0xeeu8; 512];
        sector[..32].fill(0);
        sector[..name.len()].copy_from_slice(name.as_bytes());
        sector
    }

    #[test]
    fn 解析正常文件名() {
        assert_eq!(parse_ssd_name(&name_sector("uav_20261128_200133")), "uav_20261128_200133");
    }

    #[test]
    fn 空槽位与填充数据视为空() {
        assert_eq!(parse_ssd_name(&[0xeeu8; 512]), "");
        assert_eq!(parse_ssd_name(&[0x00u8; 512]), "");
        assert_eq!(parse_ssd_name(&[0xa5u8; 512]), "");
    }

    #[test]
    fn 解析起止扇区() {
        let mut sector = [0u8; 512];
        sector[0..8].copy_from_slice(&8192u64.to_be_bytes());
        sector[8..16].copy_from_slice(&325632u64.to_be_bytes());
        assert_eq!(parse_ssd_range(&sector), Some((8192, 325632)));
        assert_eq!(parse_ssd_range(&[0u8; 8]), None);
    }

    #[test]
    fn 扇区范围校验() {
        assert!(validate_ssd_range(0, 16, 1_000_000).is_ok());
        assert!(validate_ssd_range(999_984, 16, 1_000_000).is_ok());
        assert!(validate_ssd_range(0, 0, 1_000_000).is_err());
        assert!(validate_ssd_range(999_990, 16, 1_000_000).is_err());
        assert!(validate_ssd_range(u64::MAX, 2, 0).is_err());
        // 容量未知（0）时只检查数量与溢出
        assert!(validate_ssd_range(0, 16, 0).is_ok());
    }

    #[test]
    fn 槽位解析_有效文件() {
        let name = name_sector("uav_0001");
        let mut addr = [0u8; 512];
        addr[0..8].copy_from_slice(&8192u64.to_be_bytes());
        addr[8..16].copy_from_slice(&9000u64.to_be_bytes());

        match parse_ssd_slot(0, &name, Some(&addr)) {
            SsdSlot::File(f) => {
                assert_eq!(f.slot, 0);
                assert_eq!(f.name, "uav_0001");
                assert_eq!(f.start_lba, 8192);
                assert_eq!(f.end_lba, 9000);
                assert_eq!(f.size_bytes, (9000 - 8192) * 512);
            }
            _ => panic!("应解析为有效文件"),
        }
    }

    #[test]
    fn 槽位解析_地址填充或全零为不完整() {
        let name = name_sector("uav_0002");

        let mut fill = [0xEEu8; 512];
        fill[..16].fill(0xEE);
        match parse_ssd_slot(1, &name, Some(&fill)) {
            SsdSlot::Incomplete(e) => {
                assert_eq!(e.slot, 1);
                assert_eq!(e.name, "uav_0002");
                assert!(e.reason.contains("0xEE"));
            }
            _ => panic!("应解析为不完整条目"),
        }

        let zero = [0u8; 512];
        match parse_ssd_slot(2, &name, Some(&zero)) {
            SsdSlot::Incomplete(e) => assert!(e.reason.contains("全 0")),
            _ => panic!("应解析为不完整条目"),
        }
    }

    #[test]
    fn 槽位解析_空槽与异常名称() {
        // 全 0 / 0xFF 填充视为文件表结束
        assert!(matches!(parse_ssd_slot(0, &[0u8; 512], None), SsdSlot::Empty));
        assert!(matches!(
            parse_ssd_slot(0, &[0xFFu8; 512], None),
            SsdSlot::Empty
        ));

        // 既不是文件名也不是填充的残留数据
        let mut junk = [0u8; 512];
        junk[0] = 0x12;
        junk[1] = 0x34;
        match parse_ssd_slot(3, &junk, None) {
            SsdSlot::Corrupt(reason) => assert!(reason.contains("格式异常")),
            _ => panic!("应判定为名称扇区格式异常"),
        }
    }
}
