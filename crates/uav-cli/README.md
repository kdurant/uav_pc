# uav CLI

UAV 采集卡现场调试命令行工具。与上位机 GUI 共用 `uav-device` 的协议实现（帧编解码、状态解析、激光器/电机命令），通过 UDP 直接与设备通信。

## 构建

```bash
# 在仓库根目录
cargo build --release -p uav-cli
# 产物：target/release/uav（Windows 为 uav.exe）
```

`uav` 与 `uav-pc`（GUI）可以放在同一目录，共用同目录下的 `config.toml`。

## 与 GUI 的关系

两者的本地 UDP 端口都取自 `config.toml [basic].local_port`，**不能同时运行**：

- 端口被占用时 CLI 退出码为 `5`，并提示先关闭 GUI
- CLI 查询状态后会发送 `0x0102(0)` 关闭设备推送，退出后 GUI 重新连接即可恢复

## 设备地址

优先级：`--ip` > `config.toml` 的 `[basic].device_ip`（`broadcast_search = false` 时）> 广播发现。

广播发现到多台设备时会列出全部并要求用 `--ip` 指定，不会自动挑选。

## 常用命令

```bash
# 发现设备
uav discover

# 读取一次状态（关键指标）
uav status

# 持续刷新（Ctrl-C 退出）
uav status -w

# 输出 JSON，便于脚本处理
uav --ip 192.168.1.10 status --json

# 激光器（仅 nanjing_20k / connet_20k 协议）
uav laser status
uav laser open
uav laser close
uav laser mode 1          # 0 内触发 / 1 外触发
uav laser current 4300    # mA
uav laser freq 20000      # Hz

# 电机
uav motor status
uav motor init
uav motor run 100         # r/s
uav motor stop
uav motor move 12345      # 编码器步数
uav motor home            # 默认回零方法 34
uav motor home-stop

# 采集参数
uav capture show
uav capture set --len 6000 --first-pos 100 --first-len 200 \
                --second-pos 400 --second-len 400 --sum-level 1000 --min-level 500
uav capture start
uav capture stop

# 触发方式
uav trigger inner | external | pin

# 设备端文件与命令
uav gps                   # GPS 数据文件列表
uav sh "df -h"            # 执行任意 shell 命令（0x0110）
```

危险操作（激光器开关/电流/重频、电机动作、采集启停）默认需要输入 `y` 确认，`-y/--yes` 可跳过。

## 退出码

| 码 | 含义 |
|---|---|
| 0 | 成功 |
| 1 | 运行失败（设备无应答、超时、命令被拒绝等） |
| 2 | 参数错误 |
| 4 | 未发现设备 / 多台设备未指定 `--ip` |
| 5 | 本地端口绑定失败（GUI 正在运行或 `local_ip` 不是本机地址） |

## 日志

默认只输出警告。需要排查时：

```bash
RUST_LOG=debug uav status
```
