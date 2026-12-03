//! SSD 文件表读取（PIO 扇区读，命令 0x0400）
//!
//! 文件表布局与设备端一致：
//! - 第 `2i` 扇区：文件名（前 32 字节，0x00 填充）
//! - 第 `2i+1` 扇区：起始/结束扇区（各 8 字节大端）
//! 数据区从 `SSD_DATA_START` 开始，文件表最多 `SSD_MAX_FILES` 条。

use crate::session::DeviceSession;
use serde::Serialize;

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
}
