# SwdScope (`swdscope`)

<p align="center">
  <a href="README.md">English</a> | <strong>简体中文</strong>
</p>

**SwdScope** 是一款纯 Rust 编写的跨平台 **无侵入 SWD 实时变量示波器**、**多源二进制协议可视化工具**、**在线 RAM 调参工作台**、**Perfetto RTOS 时间轴桥接器** 与 **AI Agent 闭环调参 MCP Server**。

<p align="center">
  <img src="docs/assets/swdscope-workbench.png" alt="SwdScope 桌面工作台预览：FOC 电机实时波形、在线调参控件、FFT 频谱与 RTT 日志" width="900">
</p>

> *“无需修改一行固件代码，拖入 `.elf` 即可通过 SWD 以 kHz 级频率实时绘制 MCU 内存波形、在线拖动滑块调 PID 参数，并统一接管高速 RTT、串口二进制协议与 Perfetto RTOS 时间轴。”*

---

## 核心特性

- **零硬件 5 秒上手（Demo Mode First）**：
  - 首次启动即可点击顶栏 **`▶ Try Demo: Virtual FOC Motor`**（或运行 `swdscope --demo`），立即体验 2 kHz 虚拟 FOC 电机波形、在线拖动 PID 滑块观察阶跃响应收敛、数字触发捕捉毛刺、FFT 频谱、XY 李萨如图、RTT 日志及 Perfetto 时间轴导出，无需手边插着开发板。
- **无侵入 ELF / DWARF 符号解析引擎 (`swdscope-elf`)**：
  - 基于 `object` + `gimli`（支持压缩调试段）解析全局变量、文件级 `static` 变量、深层嵌套 `struct`/`class`/`union`、**DWARF 4 & DWARF 5 位域（Bitfields）**、**枚举字典（Enums）**、`const`/`volatile`/`typedef` 修饰符，以及自动识别 Flash/`.rodata` 只读区。
  - 仅接受已链接的固件 ELF 镜像；可重定位 `.o` 文件会被明确拒绝（请先链接成固件 ELF）。损坏或不支持的 DWARF 会报错，不会悄悄生成残缺符号表。
  - **大数组惰性分页**：如 `uint8_t rx_buf[65536]` 按 O(1) 内存展开，支持翻页与下标直跳，绝不卡死 UI。
  - **ELF 编译热重载（Hot-Reload）**：使用 `notify` 监听 `.elf` 重编（250ms 防抖 + ELF 头部完整性校验，防止链接器未写完抢读），按 `canonical_path`（如 `g_motor_ctrl.foc[0].i_q`）无缝重映射最新地址。
- **SWD 离散地址合并采样与外设安全隔离 (`swdscope-transport`)**：
  - 基于 `probe-rs` 支持 ST-Link V2/V3、J-Link、CMSIS-DAP、ESP USB-JTAG，全程 **非停机（Non-halting）** 后台读写 RAM。
  - **贪心地址合并算法（Coalesced Block Reads）**：将相邻 SRAM 变量自动合并为 4 字节对齐的 32-bit MEM-AP 突发块读取，大幅消除 USB 往返延迟，采样率提升 10×~30×。
  - **硬件级外设安全护栏**：严禁跨越或合并读取外设寄存器空间（ARM Cortex-M `0x4000_0000..0x6000_0000`、PPB `>= 0xE000_0000` 及自定义 MMIO 区域），彻底杜绝误读 `USART_DR` / `SPI_DR` 导致硬件读清零（Read-to-Clear）副作用。
  - **高优先级在线改参（Live Tuning）**：独立高优写入队列在每次采样前优先排空。写值会按变量类型/缩放与只读元数据严格校验，越界值直接拒绝而不会静默截断；16/32 位写入遵守目标端序。位域仅在 SRAM 上执行非原子 RMW，对外设/PPB 寄存器一律拒绝。
- **三级多源协议引擎 (`swdscope-protocol` + `target-sdk/c/swdscope_target.h`)**：
  - **Tier 1（零配置文本流）**：自动识别 Teleplot 语法（`>iq:1.24`）与带表头 CSV（`time`、`time_s`、`time_ms`、`time_us`、`time_ns` 等），将波形与普通 RTT/UART 日志自动分流；跨分块的多字节 UTF-8 会正确重组，无时间戳数据会获得严格递增的主机时间戳。
  - **Tier 2（YAML 声明式自定义二进制帧）**：编写 `protocol.yaml` 即可支持 `magic_header` / `cobs` / `fixed_length` 组帧、CRC-16 CCITT/Modbus / CRC-32 IEEE / checksum8 校验、端侧硬件时间戳与线性缩放。
  - **Tier 3（单头文件 C99/C11 高速采样 SDK）**：引入 [`target-sdk/c/swdscope_target.h`](target-sdk/c/swdscope_target.h)，在 20kHz~50kHz PWM 中断末尾调用 `SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle)`，通过 SEGGER RTT Up-Channel 1 输出。实现时必须定义一种输出 sink：`SWDSCOPE_USE_SEGGER_RTT`（用 `SEGGER_RTT_ConfigUpBuffer(..., SEGGER_RTT_MODE_NO_BLOCK_SKIP)` 配置上通道 1），或自定义 `SWDSCOPE_WRITE_BYTES(ptr, len)`；`SWDSCOPE_USE_INTERNAL_RING` 仅供离线/单元测试缓冲，不会被 SWD 读取。未定义任何 sink 会触发编译期 `#error`。
- **交互式示波器、LTTB、数字触发器与 FFT (`swdscope-timeseries`)**：
  - 列式 SoA 固定容量环形缓冲区（推入零动态分配）。GUI 默认每通道 2¹⁷ = 131,072 点（约 2 MiB/通道，按 16 B/样本计），协议动态发现通道为 2¹⁶；库 API 仍支持至 2²¹ 供基准测试/高级用法。
  - **LTTB 动态视口降采样**：返回至多指定数量的真实采样顶点（GUI 每帧 ≤4096 个），用于降低 `wgpu`（Metal / DX12 / Vulkan）绘制负担；LTTB 是视觉近似算法，**不保证**保留所有单点毛刺，需要逐点精度时请使用 CSV 导出或触发捕获。界面刷新受窗口/合成器重绘率限制（常见可达 120 FPS，取决于硬件）。
  - 完整软件数字触发状态机（`Auto` / `Normal` / `Single`；上升沿、下降沿、双边沿、窗口进/出 + 迟滞 + 预触发比例）、双游标测量（`Δt`、`1/Δt Hz`、`Δy`）、XY 李萨如图、`rustfft` 实时频谱与 CSV 导出。
- **Google Perfetto 一键桥接 (`swdscope-trace`)**：
  - 使用 `prost` 生成原生 Perfetto Protobuf（`.pftrace`），点击 **`Open Perfetto ↗`** 即在本地启动带 CORS 头的临时 HTTP 桥（`127.0.0.1:9001/trace.pftrace`）并唤起浏览器秒开 `ui.perfetto.dev`，免去手动导出上传。
- **内置 AI Agent MCP Server (`swdscope --mcp`)**：
  - 标准 stdio JSON-RPC 2.0 MCP 服务，暴露 `list_firmware_symbols`、`capture_waveform_stats`（均值/峰峰值/RMS/相对阶跃或触发时刻的上升时间/超调量/调节时间/FFT 主频，以及行数不超过 `downsample_points` 的时间对齐 LTTB CSV）、`write_variable`（类型/范围校验并回读）与 `export_perfetto_trace`，支持 AI Agent 自主闭环整定 PID 参数。

---

## 硬件安全与前置条件

- **固件 ELF 必须与目标匹配。** 硬件模式加载/连接前必须具备 ELF 符号表；切换探针会清空旧的 Demo/符号表与监视变量；MCP `--chip` 在缺少 `--elf` 时拒绝启动。硬件连接期间 `list_firmware_symbols` 不能切换其他 ELF。ELF 热重载后，新版中缺失的符号会被标记为 stale 并停止轮询/写值。
- **在线写值有保护。** 只读变量、项目声明的只读内存区域、非有限数值以及超出标量/位域范围的值都会被拒绝。位域写仅对 SRAM 执行非原子 RMW，外设/PPB 地址一律拒绝；请勿对有写 1 清零位或读副作用的外设寄存器使用位域 RMW。
- **MCP 说明。** 硬件采集带 `step_target_iq` 时，会用 `step_baseline` 初始化并向 `step_variable`（默认在存在时使用 `g_motor_ctrl.foc[0].target_iq`，否则必须显式指定）写入目标值；无法解析时返回明确错误。`step_applied` 只在真正写入后为 true，阶跃指标以写入时刻相对触发快照定位。写入校验按解码后的强类型值精确比较读回值（整数/位域不使用宽松相对误差）。`export_perfetto_trace` 只允许写入 MCP 服务工作目录内的相对 `.pftrace` 路径，拒绝目录穿越、Windows 设备名/备用数据流与符号链接，不覆盖已有文件；未捕获到 Trace 事件时报错（硬件需目标端 SDK Trace 包）。
- **UART / 协议说明。** 加载 `protocol.yaml` 后串口切换为二进制帧解码，并应用其中的 `transport.baudrate`；若串口已打开，会先按新波特率重新打开再切换解码器。点击 **Unload protocol (Text mode)** 可恢复 Teleplot/CSV/日志文本解析。协议 YAML 会校验大小、字段、帧长与 CRC 位置（CRC 必须位于帧尾）。打开期间端口/波特率控件会锁定；读取队列满时在用户态丢弃并逐字节计数，通过界面/toast 提示。UART/协议动态通道可用于绘图、FFT 与 CSV 导出；GUI 触发源为已监视的 SWD/Mock 通道，无关动态批次不会推进触发计时器。
- **采样/FFT 注意。** FFT 假设均匀采样，采样间隔明显不均匀或存在丢轮询时界面会警告。动态协议通道数量有上限（32），避免内存无限增长。
- **构建前置条件。** 需要支持 edition 2024 的稳定 Rust 工具链（Rust 1.85+，本地测试使用 1.96）。Windows 需 MSVC Build Tools（`hidapi` 编译需要 C 编译器）；Linux 需 CI 中列出的 udev/GTK/X11 开发包，并安装下方 udev 规则。没有匹配的硬件与固件时无法验证真实探针链路；CI 与本地回归覆盖单元/集成测试、Mock 端到端采集、CLI 基准与 C SDK 严格编译检查。

### C SDK 输出 Sink 示例

```c
#define SWDSCOPE_USE_SEGGER_RTT
/* SEGGER_RTT_ConfigUpBuffer(1, "SwdScope", buf, sizeof(buf), SEGGER_RTT_MODE_NO_BLOCK_SKIP); */
#include "swdscope_target.h"

void control_isr(void) {
    SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle); /* Up-Channel 1，20-50 kHz */
}
```

自定义输出可在实现 include 前定义 `SWDSCOPE_WRITE_BYTES(ptr, len)`；Trace 宏与离线内部环形缓冲测试用法见头文件注释。

---

## 快速开始

### 启动桌面工作台（虚拟 FOC 电机 Demo 模式）

```bash
cargo run --release --bin swdscope -- --demo
```

### 加载示例工程与 ARM Cortex-M4 ELF 固件

```bash
cargo run --release --bin swdscope -- --config examples/mock_foc_motor/swdscope.yaml
```

工程 YAML 内的相对路径优先相对于 YAML 所在目录解析（示例中为 `foc_motor.elf`），绝对路径按原样使用。缺少有效 `elf_path` 的硬件工程会被拒绝，绝不会使用 Demo 符号表连接。

### 运行无头全链路基准测试（三线程管线 + 200 万点 LTTB + FFT + Perfetto）

```bash
cargo run --release --bin swdscope -- --headless-bench
```

### 启动 AI 闭环调参 MCP Server (`swdscope --mcp`)

```bash
# 使用内置虚拟 FOC 电机直接体验 AI 自动整定 PID：
swdscope --mcp

# 连接真实物理目标板（如 STM32G474）：
swdscope --mcp --elf build/firmware.elf --chip STM32G474RETx
```

硬件 MCP 模式必须同时提供 `--elf`（匹配的已链接固件 ELF）与 `--chip`；Mock 模式（`swdscope --mcp`，或无 `--chip` 的 `--elf <file>`）驱动虚拟电机。

MCP 客户端配置示例：
```json
{
  "mcpServers": {
    "swdscope": {
      "command": "swdscope",
      "args": ["--mcp", "--elf", "examples/mock_foc_motor/foc_motor.elf"]
    }
  }
}
```

---

## Linux USB 探针权限配置 (`udev`)

在 Linux 下建议安装 `probe-rs` 官方 `udev` 规则，以免除 `sudo` 权限运行：

```bash
curl -L https://probe.rs/files/69-probe-rs.rules | sudo tee /etc/udev/rules.d/69-probe-rs.rules
sudo udevadm control --reload-rules && sudo udevadm trigger
```

---

## 仓库模块结构

```text
SwdScope/
├── crates/
│   ├── swdscope-core/        # 公共基础类型、外设安全域规则、swdscope.yaml 配置与消息定义
│   ├── swdscope-elf/         # ELF + DWARF 零拷贝符号解析、惰性数组与热重载监听
│   ├── swdscope-transport/   # 地址合并规划器、probe-rs 非停机读写、RTT、UART 与虚拟 FOC 电机
│   ├── swdscope-protocol/    # Teleplot/CSV、YAML 二进制帧（Magic/COBS/Fixed+CRC）与 C-SDK 解码
│   ├── swdscope-timeseries/  # 列式 SoA 环形缓冲、LTTB 降采样、数字触发状态机、FFT 与 CSV 导出
│   ├── swdscope-trace/       # 原生 Perfetto .pftrace Protobuf 编码器与本地 CORS HTTP 桥
│   ├── swdscope-mcp/         # 标准 stdio JSON-RPC 2.0 MCP Server（供 AI Agent 读波形调参）
│   └── swdscope-app/         # eframe + egui (wgpu) + egui_tiles + egui_plot 跨平台桌面主程序
├── target-sdk/c/
│   └── swdscope_target.h     # 零依赖单头文件 C99/C11 端侧高速采样与 Trace 库
└── examples/mock_foc_motor/  # 编译为示例 ELF 的 C 符号布局 fixture（并非可直接烧录运行的电机固件）、协议与工程 YAML
```

---

## 开源协议

本项目采用 Rust 社区标准的双许可证，您可以任选其一使用：

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))
