# SwdScope

<p align="center">
  <a href="README.md">English</a> | <strong>简体中文</strong>
</p>

<p align="center">
  <img src="docs/assets/swdscope-workbench.png" alt="SwdScope 桌面工作台：虚拟 FOC 电机实时波形、调参控件、FFT 频谱与 RTT 日志" width="900">
</p>

**SwdScope** 是一款纯 Rust 编写的跨平台嵌入式固件桌面工作台。它通过 SWD 读取已链接 ELF 中的变量，无需暂停 CPU，也无需修改固件；同时提供实时绘图、安全的 RAM 调参、RTT/UART 与自定义二进制遥测解码、波形分析、Perfetto 时间轴导出，以及供脚本或 AI Agent 使用的 MCP 服务。

## 功能

- **实时查看固件变量。** 从 DWARF 解析嵌套结构体、惰性大数组、位域与枚举。重新编译 ELF 后可在不重启会话的情况下重新加载。硬件目标需要带调试信息的已链接 ELF，不接受可重定位 `.o` 文件。
- **安全地通过 SWD 采样。** `probe-rs` 支持 ST-Link V2/V3、J-Link、CMSIS-DAP 与 ESP USB-JTAG。轮询不会暂停 CPU，并会合并读取相邻的 SRAM 变量。自动访问仅限受信任的内存范围；外设与未分类地址会被拒绝。
- **分析波形。** 支持实时绘图、缩放、双游标、XY 图、数字触发、FFT 频谱、LTTB 视口降采样与 CSV 导出。
- **在线调整可写 RAM。** 修改前按变量类型、调参上下界和权限校验，写入后按声明类型读回确认。非法或过期写入会被拒绝。
- **读取 RTT、UART 与自定义遥测。** 文本输入支持 Teleplot 语法和 CSV。`protocol.yaml` 可描述带帧头的二进制数据：magic header、COBS、定长帧、CRC、线性缩放与设备时间戳。高速采集可使用下方的 C SDK。
- **共享结果与自动化。** 导出原生 Perfetto `.pftrace` 时间轴并通过本地桥接打开；也可以让 MCP 客户端列出符号、采集波形、写入变量和导出 Trace。

## 快速开始

适用于 Windows x64、Linux x86-64 和 macOS Apple Silicon 的预编译包可从 [GitHub Releases](https://github.com/Harrison-1eo/SwdScope/releases) 下载，每个压缩包都附有 SHA-256 校验文件。当前发布构建未签名也未公证：Windows SmartScreen 可能发出警告，macOS Gatekeeper 可能阻止打开；macOS 用户可从源码构建或使用另行签名的构建。

在仓库中运行（需要 Rust 1.96 或更新版本）：

```bash
# 内置虚拟 FOC 电机与 PID 演示
cargo run --release --locked --bin swdscope -- --demo

# 带通道、调参控件与触发器的示例工程
cargo run --release --locked --bin swdscope -- --config examples/mock_foc_motor/swdscope.yaml
```

内置演示不需要硬件。示例工程使用符号布局 fixture，并不是可直接烧录到电机控制器的固件。

连接硬件时，在顶栏选择探针，设置芯片、SWD 时钟和 RTT 选项，点击 **Load ELF** 选择与目标固件匹配的已链接 ELF，然后点击 **Connect**，在 ELF Symbols 树中勾选变量。工程文件（`swdscope.yaml`）保存传输、ELF 路径、通道、调参范围与触发设置。工程内的相对路径基于该 YAML 文件所在目录解析，而不是相对于进程工作目录。

### MCP 服务

`swdscope --mcp` 通过 stdio 提供 JSON-RPC 服务，暴露 `list_firmware_symbols`、`capture_waveform_stats`、`write_variable` 与 `export_perfetto_trace`。

```bash
swdscope --mcp                                         # 虚拟电机
swdscope --mcp --elf build/firmware.elf --chip STM32G474RETx
swdscope --mcp --config swdscope.yaml
```

硬件 MCP 模式必须同时给出 `--elf` 与 `--chip`，或通过 `--config` 指定硬件工程。让 MCP 客户端启动 SwdScope 可执行文件并传入以上参数；由于客户端工作目录可能不同，请使用绝对路径。硬件 MCP 连接丢失后需要重启服务。

### 高速采集 C SDK

[`target-sdk/c/swdscope_target.h`](target-sdk/c/swdscope_target.h) 是 C99/C11 单头文件 SDK。在一个翻译单元中定义 `SWDSCOPE_IMPLEMENTATION`，并在 include 头文件之前选择 `SWDSCOPE_USE_SEGGER_RTT`（先配置 RTT Up-Channel 1）或自定义 `SWDSCOPE_WRITE_BYTES` sink。在 ISR 中调用 `SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle)`。头文件中说明了 RTT 配置、多执行上下文的加锁方式与离线测试环形缓冲区。

## 硬件安全

SwdScope 可以修改 RAM，因此依赖准确的内存映射。在使用真实目标前：

- 使用与运行固件匹配的已链接 ELF；不要在符号缺失或调试信息过期时连接。
- 自动读取仅覆盖已验证的 SRAM 和只读 Flash，写入仅限已验证的可写 SRAM。外设寄存器、PPB 与未分类地址会被拒绝。ELF 的 `SHF_WRITE` 标志不足以证明内存可安全访问。
- `memory_regions` 是受信设备描述。自定义内存布局与非 Cortex-M 目标必须声明真实的 SRAM 和 Flash 范围；切勿把外设或 PPB 范围标记为 SRAM。非空内存映射会替代默认的 Cortex-M SRAM 回退范围，因此请列出所有需要的范围。
- 只读变量、超出声明类型或调参范围的值，以及对非安全 SRAM 的写入都会被拒绝。只有按声明类型读回的值与写入一致时才报告成功。位域写入使用非原子读改写。

内存区域使用半开区间（不包含 `end`）；`kind` 可为 `sram`、`flash`、`peripheral`、`private_peripheral_bus` 或 `unknown`：

```yaml
memory_regions:
  - name: SRAM
    start: 0x20000000
    end: 0x20020000      # 仅为示意，请使用器件的实际边界
    kind: sram
    writable: true
  - name: Flash
    start: 0x08000000
    end: 0x08100000
    kind: flash
    writable: false
```

FFT 分析假设采样近似均匀，LTTB 降采样可能掩盖单点毛刺。需要保留每个样本时，请使用触发捕获或 CSV 导出。自动化测试与 Mock 模式不能替代在您的探针、目标与固件上的验证。

## 环境要求

- **从源码构建：** Rust 1.96 或更新版本。Windows 需要 MSVC Build Tools（用于编译 `hidapi`）。Linux 需要 libudev、X11/xkbcommon、OpenSSL 开发包，以及可用的 OpenGL、EGL 或 Vulkan 驱动。具体 Linux 包见 [CI](.github/workflows/ci.yml)。
- **发布包运行环境：** Windows 需要 Microsoft Visual C++ 2015–2022 Redistributable。Linux 需要 glibc 2.39 或更新版本、`libudev.so.1` 和可用的图形驱动。macOS 仅提供 Apple Silicon 版本，需要 Metal。
- **真实探针：** 自动化 CI 不包含硬件在环验证。在生产使用前，请在自己的探针、目标与固件上测试。命令行选项见 `swdscope --help`。

在 Linux 下安装标准的 `probe-rs` udev 规则，让普通用户也能访问调试探针：

```bash
curl -L https://probe.rs/files/69-probe-rs.rules | sudo tee /etc/udev/rules.d/69-probe-rs.rules
sudo udevadm control --reload-rules && sudo udevadm trigger
```

## 开发

`crates/` 下的工作区包含 ELF、传输、协议、时序、Trace、MCP 与桌面/CLI 各 crate；[`examples/mock_foc_motor/`](examples/mock_foc_motor) 包含演示 fixture 与工程文件。在仓库根目录运行：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

实现历史与详细行为说明见 [CHANGELOG.md](CHANGELOG.md)。

## 开源许可

您可以选择以下任一许可证：

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

第三方组件与内嵌字体归属见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
