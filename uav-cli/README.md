# uav CLI

UAV 采集卡现场调试命令行工具。与上位机 GUI 共用 `uav-device` 的协议实现（帧编解码、状态解析、激光器/电机命令），通过 UDP 直接与设备通信。

## 构建

```bash
# 在仓库根目录
cargo build --release -p uav-cli
# 或
just build-cli

# 产物：target/release/uav（Windows 为 uav.exe）
```

`uav` 与 `uav-pc`（GUI）可以放在同一目录，共用同目录下的 `config.toml`。

## 配置文件

- 缺省读取可执行文件同目录的 `config.toml`
- 文件不存在时自动生成一份默认配置（与 GUI 行为一致）
- 可用 `--config <FILE>` 指定其他路径

## 与 GUI 的关系

两者的本地 UDP 端口都取自 `config.toml [basic].local_port`，**不能同时运行**：

- 端口被占用时 CLI 退出码为 `5`，并提示先关闭 GUI
- CLI 查询状态后会发送 `0x0102(0)` 关闭设备推送，退出后 GUI 重新连接即可恢复

## 设备地址

优先级：`--ip` > `config.toml` 的 `[basic].device_ip`（`broadcast_search = false` 时）> 广播发现。

例外：`uav discover` **总是广播搜索**，不受 `broadcast_search` 影响；显式指定 `--ip` 时直接回显，不广播。

广播发现到多台设备时会列出全部并要求用 `--ip` 指定，不会自动挑选。

## 全局选项

| 选项              | 说明                                                   |
| ----------------- | ------------------------------------------------------ |
| `--ip <IP>`       | 设备 IP，覆盖配置文件与广播发现                        |
| `--config <FILE>` | 配置文件路径                                           |
| `--json`          | 输出 JSON，便于脚本处理；不支持与 `status -w` 同时使用 |
| `-y, --yes`       | 跳过危险操作的 `y` 确认                                |

所有子命令都接受以上全局选项，可放在子命令前或后。

## 命令一览

| 命令           | 说明                            |
| -------------- | ------------------------------- |
| `uav discover` | 广播搜索设备                    |
| `uav status`   | 读取一次设备状态，`-w` 持续刷新 |
| `uav laser`    | 激光器控制                      |
| `uav motor`    | 电机控制                        |
| `uav capture`  | 采集参数与采集开关              |
| `uav trigger`  | 设置信号采集模式                |
| `uav gps`      | 列出设备 SD 卡 GPS 文件         |
| `uav ssd`      | SSD 文件列表；`read` 子命令把扇区数据导出为文件 |
| `uav sh`       | 执行设备端 shell 命令（0x0110） |

## discover

```bash
uav discover
uav --ip 192.168.1.10 discover   # 不广播，直接回显
uav --json discover
```

发送 UDP 广播（命令字 `0x0100`），列出应答的设备 IP 与端口。

## status

```bash
uav status          # 读取一次状态（关键指标）
uav status -w       # 持续刷新，Ctrl-C 退出
uav --json status   # 输出完整 JSON（含所有 ADC/状态位字段）
```

内容包含：版本、运行时间、采集开关与参数、触发模式与频率、板载温度、电机转速、存储与 SATA、GPS、两段提取参数、状态位。

读取后会关闭设备的状态推送，避免影响下次打开 GUI。

## laser

仅支持 AA55 协议的 `nanjing_20k` / `connet_20k`，当前配置为其他类型时会直接拒绝。

```bash
uav laser status
uav laser open
uav laser close
uav laser mode 1          # 0 内触发 / 1 外触发
uav laser current 4300    # 电流，0~8000 mA
uav laser freq 20000      # 重频，1~100000 Hz
uav --json laser status
```

打开激光器后会自动重新下发电流（激光器关闭会把内部电流清零）。

`open` / `close` / `mode` / `current` / `freq` 属于危险操作，默认需要输入 `y` 确认。

## motor

通过 `0x0f00` 透传 EPOS2 电机命令。

```bash
uav motor status          # 读取实际位置与速度
uav motor init            # 初始化（故障复位/关机/暂停/速度模式）
uav motor run 100         # 以指定速度运行，0~3571 r/s
uav motor stop            # 停止
uav motor move 12345      # 绝对定位，单位编码器步数
uav motor home            # 开始回零，默认方法 34
uav motor home 20         # 指定回零方法，0~35
uav motor home-stop       # 停止回零
uav --json motor status
```

除 `status` 外都会改变设备状态，默认需要输入 `y` 确认。

## capture

```bash
uav capture show
uav capture set --len 6000 --first-pos 100 --first-len 200 \
                --second-pos 400 --second-len 400 \
                --sum-level 1000 --min-level 500
uav capture start
uav capture stop
uav --json capture show
```

`capture set` 可只指定其中几项，但至少指定一项：

| 参数               | 含义                        |
| ------------------ | --------------------------- |
| `--len <N>`        | 采样长度（点，1 点 = 1 ns） |
| `--coe <N>`        | 抽样率                      |
| `--first-pos <N>`  | 第一段起点                  |
| `--first-len <N>`  | 第一段长度（0 表示不采集）  |
| `--second-pos <N>` | 第二段搜索起点              |
| `--second-len <N>` | 第二段长度（0 表示不采集）  |
| `--sum-level <N>`  | 和阈值                      |
| `--min-level <N>`  | 值阈值                      |

`start` / `stop` 属于危险操作，默认需要输入 `y` 确认。

## trigger

```bash
uav trigger inner      # 内触发：采集卡内部定时器产生触发
uav trigger external   # 外触发：激光器同步信号触发
uav trigger pin        # 窗口回波触发：PIN 通道阈值比较触发
```

`pin` 模式会先下发 `config.toml [capture].pin_threshold` 作为触发阈值。

## gps

```bash
uav gps
uav --json gps
```

列出设备 SD 卡 GPS 目录下的文件，目录取自 `config.toml [gps].dir`。未插入 SD 卡时返回错误。

## ssd

### 列出已存储文件

```bash
uav ssd
uav --json ssd
```

扫描设备 SSD 文件表，列出已存储的数据文件（文件名、起止扇区、大小），并显示数据区末尾扇区。

- 文件表位于 SSD 前 2048 个扇区，数据区从 8192 扇区开始
- 逐槽读取（每槽 2 个扇区：文件名 + 起止地址）
- 遇到空白槽位（全 0 或 0xFF/0xEE/0xDD 填充）视为文件表结束
- 遇到有文件名但起止地址无效/缺失、或名称扇区格式异常时，立即停止扫描并返回错误原因（退出码 1）
- 设备正在存储或 SATA 未就绪时无法读取

输出示例：

```
槽位  文件名                                起始扇区      结束扇区        大小
   1  uav_20261128_200152                       8192        325632    155.0 MB
   2  uav_20261128_200203                     325632        684032    175.0 MB

共 2 个文件，数据区末尾扇区 684032
```

文件表异常时直接中止并提示原因：

```
错误: 槽位 0 文件信息不完整：land_2026_11_23_14_39_22，起止地址为 0xEE 填充（文件信息未写入）；已停止扫描
```

JSON 字段：`files[]`（`slot`、`name`、`start_lba`、`end_lba`、`size_bytes`）、`max_end_lba`、
`scanned_slots`、`first_free_slot`、`empty_slot`、`reached_end`、`error`、
`incomplete`（异常条目，含 `slot`、`name`、`start_lba`、`end_lba`、`reason`，正常时为 null）。

### 读取扇区到文件

```bash
# 读取第 0~15 扇区（共 16 个扇区），保存为 ssd_lba0_16s.bin
uav ssd read 0 16

# 指定输出文件
uav ssd read 8192 2048 -o first_mb.bin

# 覆盖已存在的文件
uav ssd read 0 16 -o file_table.bin --force
```

- `START`：起始扇区，`COUNT`：扇区数量（512 字节/扇区）
- 通过 TCP DMA（0x0401）读取，分块大小取自 `config.toml [ssd].chunk_mb`（1/2/4 MB）
- 输出为原始二进制，按 LBA 升序拼接，不包含任何文件头
- 缺省文件名：`ssd_lba<START>_<COUNT>s.bin`
- 先写入 `<FILE>.part`，成功后再重命名；失败会删除临时文件
- 进度输出到 stderr，最终结果输出到 stdout；`--json` 时输出路径、扇区范围、字节数与耗时
- 读取前会检查设备状态：正在存储或 SATA 未就绪时拒绝执行

### 擦除文件表开头（写 0）

```bash
uav ssd erase
uav -y ssd erase        # 跳过确认
uav --json ssd erase
```

通过 PIO 写命令（`0x0402` 设置 LBA + `0x0403` 写入 512 字节全 0）把第 0~127 扇区
（共 128 个扇区）写成 0，用于重新初始化文件表。

- 操作不可恢复，默认需要输入 `y` 确认
- 设备正在存储或 SATA 未就绪时拒绝执行
- 逐扇区写入后读回校验，失败自动重试；命令之间做了节流，避免设备端命令 FIFO 丢命令

## sh

```bash
uav sh "df -h"
uav sh "dmesg | tail -40"
uav sh "ps aux | head"
uav sh "cat /proc/loadavg"
uav --json sh "ls /home/root"
```

通过 `0x0110` 在设备端执行 shell 命令，设备逐行返回输出。

注意：

- 单条命令最长等待 3 秒，超出会被截断
- 每条命令都是新的 shell，`cd` 不会保留
- 输出较大时建议加 `| head` 限制

## 退出码

| 码 | 含义                                                       |
| -- | ---------------------------------------------------------- |
| 0  | 成功                                                       |
| 1  | 运行失败（设备无应答、超时、命令被拒绝等）                 |
| 2  | 参数错误                                                   |
| 4  | 未发现设备 / 多台设备未指定 `--ip`                         |
| 5  | 本地端口绑定失败（GUI 正在运行或 `local_ip` 不是本机地址） |

## 日志

默认只输出警告。需要排查时：

```bash
RUST_LOG=debug uav status
```
