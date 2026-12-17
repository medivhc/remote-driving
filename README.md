# 远程驾驶 · Rust 弱网视频原型

Linux 车端渲染可驾驶的封闭场地，将四路 H.264 视频经 QUIC 云中继发送到 Windows 或 Linux 原生控制台。驾驶员可以用键盘或 USB 方向盘、踏板操作。断网、画面冻结、使能释放都会触发车端模拟制动。

**使用边界**　当前执行器只有软件模拟车辆。没有接入实车、CAN 总线、线控底盘或物理急停回路。20 km/h、制动参数和超时阈值仅适用于本模拟器。禁止把原型视为经过功能安全验证的实车系统。

**升级提示**　当前协议为 `drive/2`，车端、云端和控制端须同时更新。旧版连接会被拒绝。

![三端联调时的 SDL 控制台](docs/console.png)

[移动网络评测](docs/lab/mobility/README.md) · [移动网络 PDF](docs/lab/mobility/report.pdf) · [双跳轨迹对照（离线 HTML）](docs/lab/mobility/index.html) · [实验方案](docs/lab/mobility/plan.md)

[v2 回归报告](docs/lab/v2/README.md) · [回归报告 PDF](docs/lab/v2/report.pdf) · [离线交互报告](docs/lab/v2/review.html) · [三端设计与协议](docs/design.md) · [模拟器设计](docs/lab/design.md)

## 在 Linux 上运行

在项目根目录执行。预编译包需要 x86-64 Linux、SDL2 运行库、libstdc++、OpenSSL 和 Bash。源码还需稳定版 Rust、C/C++ 工具链、NASM 和 SDL2 开发库。Debian 13 可用 `build-essential nasm libsdl2-dev openssl pkg-config`。首次构建需要访问 crates.io。脚本也能识别仅安装 SDL2 运行库的 Linux 镜像。

```bash
# 启动云端、网络代理、车端和中文控制台
./scripts/demo.sh normal

# 切换到 4G/5G 波动场景，程序会在带宽下降后主动降档
./scripts/demo.sh netem

# 无图形桌面的自动驾驶闭环演示，运行 12 秒，中间断网 2 秒
./scripts/demo.sh outage --headless --demo --seconds 12

# 离屏渲染，保存实际 SDL 输出
SDL_VIDEODRIVER=dummy ./scripts/demo.sh normal --demo --seconds 8 --screenshot logs/panel.bmp
```

`local` 跳过弱网代理，仍经云中继。`reconnect` 注入 6.5 秒断网以触发重连。默认 `normal` 模拟 6 Mbps 上行和 50 ms RTT。退出驾驶台或按 Ctrl+C 时，启动脚本会停止本次启动的子进程。每次运行的日志存于 `logs/`。在源码目录中脚本会构建 Release，在预编译包内直接运行 `bin/`。

### 手动驾驶

先确认主视角实时更新，网络正常且车辆处于监看模式。按住空格并按 G 接管，保持按住空格，再用 W 加速。松开空格会制动并释放控制权。车辆停稳后按 T 复位，重新接管才能继续驾驶。

| 操作 | 输入 |
| --- | --- |
| 使能并申请接管 | 按住空格，按 G |
| 加速、制动、转向 | W、S、A / D |
| 前进和倒车切换 | 接管后保持静止，按 R，主视角随挡位切换 |
| 监看时选择前、后、左、右 | 数字 1、2、3、4 |
| 释放、紧急停车、停稳复位 | X、E、T |
| 键盘 / 方向盘切换 | 未接管时按 J |
| 退出 | Esc |

方向盘模式默认使用 0 号 USB 摇杆，按钮 0 为保持使能，按钮 1 为急停。按 G 接管。先在监看模式按设备原始值修改 [轴校准配置](configs/wheel.toml)，重启后生效。转向数组为轴编号、左端、中心、右端。踏板数组为轴编号、松开值、占位值、踩到底的值。交换两个端点可反向，死区为满量程的比例。拔出设备或窗口失焦会撤销使能。

`--demo` 是显式开启的模拟测试输入，自动尝试一次接管并加速，勿用于手动驾驶。可组合 `--seconds N`、`--freeze-after N`、`--stop-after N`、`--reset-after N`、`--release-after N`。时间单位为启动后的秒。单独使用 `--headless` 仍会真实解码，统计截至解码图像被消费，不计 SDL 显示。

## 分机部署

在 Linux 开发机执行 `./scripts/build.sh` 和 `./scripts/certs.sh`。后者创建 14 天有效的开发证书，已有 CA 时停止以保护现有密钥。把对应的配置和文件按下表分发到各自工作目录。具体路径相对启动目录，密钥需要限制为服务账号可读。

| 节点 | 从根目录启动 | 需要的 certs 文件 |
| --- | --- | --- |
| 云端 | `target/release/cloud configs/cloud.toml` | ca.pem、relay.pem、relay.key、准入名单中的客户端公钥证书 |
| 车端 | `target/release/vehicle configs/vehicle.toml` | ca.pem、vehicle.pem、vehicle.key |
| 控制端 | `target/release/console configs/console.toml` | ca.pem、console.pem、console.key |
| 第二控制端 | `target/release/console configs/observer.toml` | ca.pem、observer.pem、observer.key |

- 预编译 Linux 包将上表的 `target/release/` 改为 `bin/`。控制端另需 `configs/wheel.toml`。Windows 在解压目录运行 `.\console.exe configs/console.toml`。
- 开发配置全部监听本机。分机部署时将云端 `address` 设为目标网卡的 IP 和 UDP 端口，例如 `0.0.0.0:5443`，仅对授权网络开放。把车端与控制端的 `address` 设为可达的云端 IP 和端口，`RD_ADDRESS` 可临时覆盖该项。保留 `server_name = "relay.local"` 以匹配开发证书的 DNS 名。
- CA 私钥只在发证机保管。三个程序均无需 CA 私钥。每个终端只使用自己的私钥。增加车辆需要单独发证并在云端 `[[peers]]` 中为该车配置对应名称、角色、车辆编号和公钥证书。证书更新后重启相关进程。
- `observer` 是用于争抢测试的第二个授权控制账号，同样能够申请驾驶权或发送急停。不要把它分发给只应观看视频的用户。云端能访问转发的明文，须在受信任的环境部署。
- 网络代理只用于本地试验。单独运行 `target/release/netem configs/netem.toml` 后，仅车端设置 `RD_ADDRESS=127.0.0.1:5543`。控制台正常连接中继。

## Windows 构建

在装有 MSVC C++ 工具、Rust MSVC、CMake 和 NASM 的 Windows x64 主机上运行 `.\scripts\windows.ps1`。该路径通过 Cargo 的 `bundled` 特性构建 SDL2。另一条已验证编译的路径是 Linux 交叉编译，需要 `rustup target add x86_64-pc-windows-gnu`、MinGW-w64 POSIX 和 SDL2 的官方 MinGW 开发包。将 `SDL2_MINGW` 指向解压后含 `x86_64-w64-mingw32` 的目录，执行 `scripts/cross-windows.sh`。生成目录是 `dist/windows/`，证书按上表单独部署。

## 弱网实验室

Linux 上用 Python 3.11 以上版本运行，无需修改系统网络或安装 Python 第三方包。每轮独立启动三端和两套 Rust UDP 代理，车云、云控链路可以分别设置带宽、单向时延、排队、丢包、乱序、复制和中断。实验只操作本机模拟车辆。

~~~bash
# 对网络模拟器做独立收发校准
python3 scripts/lab_calibrate.py

# 快速比较基线与车端下行中断
python3 scripts/lab.py base downcut --seed 101

# 一次跑完 18 个场景和 3 个种子，生成离线报告与原始测量包
python3 scripts/lab.py --events --archive

# 同步改变车云、云控两跳，测试覆盖波动、瓶颈迁移、短切换和隧道断网
python3 scripts/lab.py --matrix configs/mobility.toml --events --archive --out logs/mobile
python3 scripts/lab_audit.py logs/mobile --out logs/mobile-audit
~~~

每批次写入单独的 logs/lab-* 目录。在其 report 子目录打开 index.html 逐轮查看曲线。发生指标未达标时仍会写出报告并返回非零退出码。使用 `--events` 可记录三端逐帧事件。使用 `--replay` 可在禁止接管的条件下回放固定运动轨迹。[新门槛和复算说明](docs/lab/design.md#v2-验收)包含独立的连续驾驶与恢复检查。

移动策略默认开启。可在三端同时设置 `RD_MOBILE_CC=0` 做对照。见[采集轨迹格式、实验口径与复算](docs/lab/mobility/README.md)。

[v2 的 75 轮验收表](docs/lab/v2/assessment.csv) · [原始测量与复算](docs/lab/v2/raw/README.md) · [默认矩阵](configs/lab.toml) · [自定义场景与统计口径](docs/lab/design.md)

[改进方案](docs/lab/improvement-plan.md) · [首版弱网评测](docs/lab/README.md) · [早期联调报告](docs/report.md)

云端可选 `RD_OBSERVER_PREVIEW=1`，为拥塞的旁观连接提供 256×144 单路监看预览，最高 5 FPS。预览帧不能用于驾驶。此功能默认关闭，详见[处理范围和限制](docs/design.md#低速旁观端)。

## 测试与观测

```bash
./scripts/build.sh test
cargo fmt --all -- --check
cargo clippy --release --workspace --locked --all-targets -- -D warnings
python3 scripts/check.py
python3 scripts/check.py freeze outage weak reconnect
```

联调脚本仅依赖 Python 3 标准库，使用 SDL2 离屏驱动和真实 QUIC 数据包，执行前关闭同端口的本地演示。测试会在 `logs/check-*/` 保存每个进程日志和 BMP 截图。全套 9 项测试约需两分钟。正常场景要求主视角平均至少 28 FPS、P95 不高于 180 ms 且三路辅视角均持续出图。弱网不承诺连续满帧。测试主机应避免并行编译和其他重负载。

本机 Prometheus 文本指标可用 `curl http://127.0.0.1:9511/metrics` 读取。云端端口 9510，车端 9511，控制端 9512，第二控制端 9513。配置中删除 `metrics` 字段可停用。以 `RUST_LOG=info` 启动车端可查看 `adapt` 调整原因和两跳测量。一键演示改用 `RD_LOG`。

业务和协议均使用 Rust。视频编解码通过 openh264 绑定源码编译的 Cisco OpenH264，桌面使用 SDL2。界面字体是 Noto Sans CJK SC 的字形子集，许可见 [OFL](apps/console/assets/OFL.txt)。面向产品分发前应检查 H.264 专利许可、第三方依赖和平台要求。
