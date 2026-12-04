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

const CMD_SSD_SECTOR_READ: u16 = 0x0400;
const SSD_READ_TIMEOUT_MS: u64 = 800;
const SSD_READ_RETRIES: usize = 3;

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

/// SSD 文件表扫描结果
#[derive(Debug, Clone, Serialize)]
pub struct SsdDirectory {
    pub files: Vec<SsdFile>,
    /// 数据区已分配到的末尾扇区（下一个文件从这里开始写）
    pub max_end_lba: u64,
}

/// 解析名称扇区：前 32 字节为 ASCII 文件名，遇 0x00 结束
///
/// 全填充字节或含不可打印字符时视为空槽位。
fn parse_ssd_name(sector: &[u8]) -> String {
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

    /// 扫描 SSD 文件表，返回有效文件列表与数据区末尾
    pub async fn list_ssd_files(&self, ip: &str) -> Result<SsdDirectory, String> {
        let mut files = Vec::new();
        let mut max_end = SSD_DATA_START;
        let mut empty_run = 0usize;

        for slot in 0..SSD_MAX_FILES {
            let name_sector = self.read_ssd_sector(ip, (2 * slot) as u64).await?;
            let name = parse_ssd_name(&name_sector);
            if name.is_empty() {
                empty_run += 1;
                if empty_run >= SSD_EMPTY_STOP {
                    break;
                }
                continue;
            }
            empty_run = 0;

            let addr_sector = self.read_ssd_sector(ip, (2 * slot + 1) as u64).await?;
            let Some((start, end)) = parse_ssd_range(&addr_sector) else {
                continue;
            };
            if start >= SSD_DATA_START && end > start {
                max_end = max_end.max(end);
                files.push(SsdFile {
                    slot,
                    name,
                    start_lba: start,
                    end_lba: end,
                    size_bytes: (end - start) * SSD_SECTOR_SIZE,
                });
            } else if start >= SSD_DATA_START {
                // 已创建但结束地址未写入：避免新文件覆盖其数据区
                max_end = max_end.max(start);
            }
        }

        Ok(SsdDirectory {
            files,
            max_end_lba: max_end,
        })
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
}
