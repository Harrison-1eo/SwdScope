# SwdScope (`swdscope`)

<p align="center">
  <a href="README.md">English</a> | <strong>简体中文</strong>
</p>

> **100% 开源且永久免费商用（MIT OR Apache-2.0）** — 无通道数限制，无 Pro 付费墙。

**SwdScope** 是一款纯 Rust 编写的跨平台 **无侵入 SWD 实时变量示波器**、**多源二进制协议可视化工具**、**在线 RAM 调参工作台**、**Perfetto RTOS 时间轴桥接器** 与 **AI Agent 闭环调参 MCP Server**。

> *“无需修改一行固件代码，拖入 `.elf` 即可通过 SWD 以 kHz 级频率实时绘制 MCU 内存波形、在线拖动滑块调 PID 参数，并统一接管高速 RTT、串口二进制协议与 Perfetto RTOS 时间轴。”*

---

## 核心特性

- **零硬件 5 秒上手（Demo Mode First）**：
  - 首次启动即可点击顶栏 **`▶ Try Demo: Virtual FOC Motor`**（或运行 `swdscope --demo`），立即体验 2 kHz 虚拟 FOC 电机波形、在线拖动 PID 滑块观察阶跃响应收敛、数字触发捕捉毛刺、FFT 频谱、XY 李萨如图、RTT 日志及 Perfetto 时间轴导出，无需手边插着开发板。
- **无侵入 ELF / DWARF 符号解析引擎 (`swdscope-elf`)**：
  - 基于 `object` + `gimli` 零拷贝解析全局变量、文件级 `static` 变量、深层嵌套 `struct`/`class`/`union`、**DWARF 4 & DWARF 5 位域（Bitfields）**、**枚举字典（Enums）**、`const`/`volatile`/`typedef` 修饰符，以及自动识别 Flash/`.rodata` 只读区。
  - **大数组惰性分页**：如 `uint8_t rx_buf[65536]` 按 O(1) 内存展开，支持翻页与下标直跳，绝不卡死 UI。
  - **ELF 编译热重载（Hot-Reload）**：使用 `notify` 监听 `.elf` 重编（250ms 防抖 + ELF 头部完整性校验，防止链接器未写完抢读），按 `canonical_path`（如 `g_motor_ctrl.foc[0].i_q`）无缝重映射最新地址。
- **SWD 离散地址合并采样与外设安全隔离 (`swdscope-transport`)**：
  - 基于 `probe-rs` 支持 ST-Link V2/V3、J-Link、CMSIS-DAP、ESP USB-JTAG，全程 **非停机（Non-halting）** 后台读写 RAM。
  - **贪心地址合并算法（Coalesced Block Reads）**：将相邻 SRAM 变量自动合并为 4 字节对齐的 32-bit MEM-AP 突发块读取，大幅消除 USB 往返延迟，采样率提升 10×~30×。
  - **硬件级外设安全护栏**：严禁跨越或合并读取外设寄存器空间（ARM Cortex-M `0x4000_0000..0x6000_0000`、PPB `>= 0xE000_0000` 及自定义 MMIO 区域），彻底杜绝误读 `USART_DR` / `SPI_DR` 导致硬件读清零（Read-to-Clear）副作用。
  - **高优先级在线改参（Live Tuning）**：独立高优写入队列在每次采样前优先排空；对齐标量执行总线级原子写入，位域改参执行 RMW 并在 UI 上标注醒目的 `⚡ RMW` 黄色警示徽章。
- **三级多源协议引擎 (`swdscope-protocol` + `target-sdk/c/swdscope_target.h`)**：
  - **Tier 1（零配置文本流）**：自动识别 Teleplot 语法（`>iq:1.24`）与带表头 CSV，将波形与普通 RTT/UART 日志自动分流。
  - **Tier 2（YAML 声明式自定义二进制帧）**：编写 `protocol.yaml` 即可支持 `magic_header` / `cobs` / `fixed_length` 组帧、CRC-16 CCITT/Modbus / CRC-32 IEEE / checksum8 校验、端侧硬件时间戳与线性缩放。
  - **Tier 3（单头文件 C99/C11 高速采样 SDK）**：引入 [`target-sdk/c/swdscope_target.h`](target-sdk/c/swdscope_target.h)，在 20kHz~50kHz PWM 中断末尾调用 `SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle)`（耗时 < 0.3µs），通过 SEGGER RTT Up-Channel 1 突破 SWD 轮询带宽天花板。
- **120 FPS 示波器、LTTB、数字触发器与 FFT (`swdscope-timeseries`)**：
  - 列式 SoA 固定容量环形缓冲区（推入零动态分配，单通道支持至 2²¹ ≈ 209 万点）。
  - **LTTB 动态视口降采样**：无论视口内有 5 万点还是 200 万点，每帧仅向 `wgpu`（Metal / DX12 / Vulkan）提交 ≤ 2400 个真实采样顶点，**100% 保留单点毛刺与过冲尖峰**。
  - 完整软件数字触发状态机（`Auto` / `Normal` / `Single`；上升沿、下降沿、双边沿、窗口进/出 + 迟滞 + 预触发比例）、双游标测量（`Δt`、`1/Δt Hz`、`Δy`）、XY 李萨如图、`rustfft` 实时频谱与 CSV 导出。
- **Google Perfetto 一键桥接 (`swdscope-trace`)**：
  - 使用 `prost` 生成原生 Perfetto Protobuf（`.pftrace`），点击 **`Open Perfetto ↗`** 即在本地启动带 CORS 头的临时 HTTP 桥（`127.0.0.1:9001/trace.pftrace`）并唤起浏览器秒开 `ui.perfetto.dev`，免去手动导出上传。
- **内置 AI Agent MCP Server (`swdscope --mcp`)**：
  - 标准 stdio JSON-RPC 2.0 MCP 服务，暴露 `list_firmware_symbols`、`capture_waveform_stats`（均值/峰峰值/RMS/上升时间/超调量/调节时间/FFT 主频及降采样 CSV）、`write_variable` 与 `export_perfetto_trace`，支持 Claude / Cursor / Antigravity 等 AI Agent 自主闭环整定 PID 参数。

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
└── examples/mock_foc_motor/  # 开箱即用的 ARM Cortex-M4 FOC 示例源码、ELF 及 YAML 工程配置
```

---

## 开源协议

本项目采用 Rust 社区标准的双许可证，您可以任选其一使用：

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))
