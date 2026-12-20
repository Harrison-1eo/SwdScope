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
  - 仅接受已链接的固件 ELF 镜像；可重定位 `.o` 文件会被明确拒绝（请先链接成固件 ELF）。损坏或不支持的 DWARF 整体拒绝而非生成部分符号：结构/属性错误向顶层传播，struct/数组成员与位域必须位于父对象范围内，单个 bit 损坏不会凭空生成指向其它真实 SRAM 字段的别名符号。尾部不完整的多维柔性数组成员（GCC 只发射其内层 subrange）被视为不可寻址并跳过，而不是误报损坏；编译器匿名成员使用 `<anonN>` 路径，不与合法 `_anon0` 成员冲突。
  - **大数组惰性分页**：如 `uint8_t rx_buf[65536]` 按 O(1) 内存展开，支持翻页与下标直跳，绝不卡死 UI。
  - **ELF 编译热重载（Hot-Reload）**：使用 `notify` 监听 `.elf` 重编（250ms 防抖 + ELF 头部完整性校验，防止链接器未写完抢读），按 `canonical_path`（如 `g_motor_ctrl.foc[0].i_q`）无缝重映射最新地址。缺失符号会标记为 stale，指向已变更/移除符号的排队写值会被取消，Mock 会话会按新布局重建。watcher 先完成订阅再立即刷新当前文件，加载空窗或关闭 Auto-Reload 期间的重编不会漏掉；符号链接重指向后会切换为监视新目标目录/文件名并移除旧目录，因此对新目标的后续原地重编也会触发；暂时悬空的链接用 `read_link` 解析，其预期目标目录一旦存在就立即监视（目录尚不存在时重载线程约每秒重试注册），随后创建新固件文件即可触发重载。ELF 文件大小、单个 CU 名称/comp_dir（32 KiB）、全局 DWARF 名称/路径复制（32 MiB）、section 名、压缩 DWARF 解压总量、scope 深度/访问数、扁平索引条目与字节数、数组维数均有硬上限，超限返回可恢复错误。不同词法块中的同名 static 获得不同且稳定的路径，规范化路径重复直接报错而非后写覆盖。ARM32 仅当 `.ARM.attributes` 证明 M-profile 时才自动分类 SRAM/Flash，其它 ARM32 ELF 进入未分类保护并要求工程显式 `memory_regions`。
- **SWD 离散地址合并采样与外设安全隔离 (`swdscope-transport`)**：
  - 基于 `probe-rs` 支持 ST-Link V2/V3、J-Link、CMSIS-DAP、ESP USB-JTAG，全程 **非停机（Non-halting）** 后台读写 RAM。
  - **贪心地址合并算法（Coalesced Block Reads）**：将相邻 SRAM 变量自动合并为 4 字节对齐的 32-bit MEM-AP 突发块读取，减少 USB 往返延迟；实际提速取决于探针、总线与变量布局，不承诺固定倍率。
  - **自动读取安全护栏**：只自动读取已验证的 SRAM（可合并）或只读 Flash/ROM（精确宽度、不合并）。外设寄存器、PPB 与未分类地址默认**完全不发起读取**，并在界面/MCP 返回明确提示，避免 `USART_DR` / `SPI_DR` 等读清零或 FIFO pop 副作用。ELF 中的 `SHF_WRITE` 不会再自动变成 SRAM 白名单；非 Cortex-M 或自定义内存布局必须在工程 `memory_regions` 中显式声明可信的 SRAM/Flash 区域。
  - **高优先级在线改参（Live Tuning）**：独立高优写入队列在每次采样前优先排空。每条排队写值绑定当前监视变量身份；写值会按类型/缩放、只读元数据、已验证安全 SRAM 与项目/UI 调参上下限 `tune_min..=tune_max` 严格校验，越界、不可逆 scale 或不安全值直接拒绝，UI、worker/transport 与 MCP `--config` 均执行该范围约束。桌面端写入成功还会立即做严格强类型读回，只有读回与预期一致才报告成功；仅收到探针 ACK 但值未生效/被覆盖会报告失败。16/32 位写入遵守目标端序。位域仅在已验证安全 SRAM 上执行非原子 RMW，对标准及自定义外设/PPB 区域一律拒绝。
- **三级多源协议引擎 (`swdscope-protocol` + `target-sdk/c/swdscope_target.h`)**：
  - **Tier 1（零配置文本流）**：自动识别 Teleplot 兼容语法（简写 `>iq:1.24`，官方 `§` 单位后缀如 `25.3§°C`，以及 `|xy`、`|t`/`|log` 标志；`|xy` 展开为 `<name>.x`/`<name>.y` 两个同时间戳通道，在 XY 图选择 y 对 x；`|t` 与 `|log` 保留为日志；继续兼容旧 `|A`/`|V`）与带表头 CSV（`time`、`time_s`、`time_ms`、`time_us`、`time_ns` 等），将波形与普通 RTT/UART 日志自动分流；跨分块的多字节 UTF-8 会正确重组，无时间戳数据会获得严格递增的主机时间戳。
  - **Tier 2（YAML 声明式自定义二进制帧）**：编写 `protocol.yaml` 即可支持 `magic_header` / `cobs` / `fixed_length` 组帧、CRC-16 CCITT/Modbus / CRC-32 IEEE / checksum8 校验、端侧硬件时间戳与线性缩放。CRC 字节序可用可选 `framing.crc.endian: little|big` 独立指定；协议与工程 YAML 都拒绝未知字段，CRC/缩放键拼错会直接报错而不是静默降级。
  - **Tier 3（单头文件 C99/C11 高速采样 SDK）**：引入 [`target-sdk/c/swdscope_target.h`](target-sdk/c/swdscope_target.h)，在 20kHz~50kHz PWM 中断末尾调用 `SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle)`，通过 SEGGER RTT Up-Channel 1 输出。在**恰好一个编译单元**中、include 头文件之前定义 `SWDSCOPE_IMPLEMENTATION`（实现会生成全局符号；其它编译单元只 include 声明，不要重复定义），并定义一种输出 sink：`SWDSCOPE_USE_SEGGER_RTT`（先提供 `SEGGER_RTT.h` 与 RTT 实现，并用 `SEGGER_RTT_ConfigUpBuffer(..., SEGGER_RTT_MODE_NO_BLOCK_SKIP)` 配置上通道 1），或自定义 `SWDSCOPE_WRITE_BYTES(ptr, len)`。自定义 sink 必须返回实际写入的字节数（可转换为 `size_t`，范围 `0..len`）；返回 `void` 或 `bool` 不兼容，短写会被视为整帧丢弃且不会重试。`SWDSCOPE_USE_INTERNAL_RING` 仅供离线/单元测试缓冲，不会被 SWD 读取。未定义任何 sink 会触发编译期 `#error`。Tier-3 Trace 可在启动阶段用 `SWDSCOPE_REGISTER_TRACK(track_id, "name")`（或 `swdscope_trace_register`）注册最多 64 字节的 UTF-8 轨道名，元数据包（`0x03`）会被主机解码器消费并应用到后续事件；未注册的 ID 仍显示 `Track_N`/`Event_N`。
- **交互式示波器、LTTB、数字触发器与 FFT (`swdscope-timeseries`)**：
  - 列式 SoA 固定容量环形缓冲区（推入零动态分配）。GUI 默认每通道 2¹⁷ = 131,072 点（约 2 MiB/通道，按 16 B/样本计），协议动态发现通道为 2¹⁶；库 API 仍支持至 2²¹ 供基准测试/高级用法。存储的时间戳严格递增：遇到时钟倒退或不可信的大幅前跳时，环形缓冲区只启动保守的新时钟段候选；未确认候选不会推进已确认（confirmed）时间轴（候选 tick 仅作为待定数据暂存/保持，不移动已确认的 frontier 或 bias），只有在连续单调 tick 确认后才提交，候选若被打断则直接丢弃且不触碰已确认的 frontier 或 bias（安全回退）。旧 epoch 的迟到样本或不明跳变会被折叠/安全钳制在 frontier 附近而不会把时间轴拉回过去。这是启发式安全处理，不是精确重启检测；已知重连/重启边界请调用 `reset_timing`。
  - **LTTB 动态视口降采样**：返回至多指定数量的真实采样顶点（GUI 每帧 ≤4096 个），用于降低 `wgpu`（Metal / DX12 / Vulkan）绘制负担；LTTB 是视觉近似算法，**不保证**保留所有单点毛刺，需要逐点精度时请使用 CSV 导出或触发捕获。界面仅在采集中按约 60 FPS 请求重绘，暂停/空闲时降低轮询频率以避免持续占用 CPU；触发快照按采集序号缓存并以同样的像素预算做 LTTB。
  - 完整软件数字触发状态机（`Auto` / `Normal` / `Single`；上升沿、下降沿、双边沿、窗口进/出 + 迟滞 + 预触发比例）、双游标测量（`Δt`、`1/Δt Hz`、`Δy`）、XY 李萨如图、`rustfft` 实时频谱与 CSV 导出。
- **Google Perfetto 一键桥接 (`swdscope-trace`)**：
  - 使用 `prost` 生成原生 Perfetto Protobuf（`.pftrace`），点击 **`Open Perfetto ↗`** 即在本地启动带 CORS 头的临时 HTTP 桥（优先 `127.0.0.1:9001/trace.pftrace`；9001 被占用时自动改用系统分配的临时端口）并打开实际桥地址，唤起浏览器秒开 `ui.perfetto.dev`，免去手动导出上传。
- **内置 AI Agent MCP Server (`swdscope --mcp`)**：
  - 标准 stdio JSON-RPC 2.0 MCP 服务，暴露 `list_firmware_symbols`、`capture_waveform_stats`（均值/峰峰值/RMS/相对阶跃或触发时刻的上升时间/超调量/调节时间/FFT 主频，以及行数不超过 `downsample_points` 的时间对齐 LTTB CSV）、`write_variable`（类型/范围校验且仅当读回精确匹配才返回成功）与 `export_perfetto_trace`，支持 AI Agent 自主闭环整定 PID 参数。`--mcp --config project.yaml` 可复用工程中的相对 ELF 路径、探针/芯片/速率、自定义 `memory_regions` 以及通道级 `tune_min..=tune_max`，写入与硬件/Mock 采集阶跃均受该包络约束。支持 2024-11-05/2025-03-26 客户端所需的 JSON-RPC 批量请求；**超限批次会在执行任何元素前整体拒绝**：最多 64 项、32 个 `tools/call`、估算 4,000,000 个采集样本单元、最多 2 次 Trace 导出且累计导出 Trace 时长不超过 10,000 ms、最多 2 次 Mock ELF 重载且累计读取不超过 256 MiB ELF 输入（重复请求即使文件未变也计入预算；单个 ELF 读取上限 256 MiB）；批次及单请求回复均受 16 MiB 上限约束；批次在执行任何元素前按各工具的保守响应大小上界预检，因此经预检拒绝的超限批次不会执行任何写入或导出副作用。Mock ELF 重载预检按预检时可见的各 ELF 文件大小计费；若文件在预检后增长，运行时会按实际字节数触发预算/单文件 256 MiB 上限并 fail-closed，但该批次中先前已处理的元素不会回滚（只有预检即拒绝的批次才保证没有任何写入/导出副作用）。MCP 采集 CSV 的数值单元格在绝对值处于 `[1e-6, 1e15)` 时使用定点十进制格式，范围外使用最短可往返科学计数法；主序列（primary）中的非有限值会先被 LTTB 过滤，对应整行被省略；次序列（secondary）的非有限单元格（或缺失时间戳）写为空单元格——绝不会出现 `nan`/`inf` 字面量；以电子表格公式前缀（`=`、`+`、`-`、`@`、制表符或回车）开头的表头名称会被加上前导单引号。重复导出共享同一单调逻辑时钟，同一 ELF 仅内容指纹未变化的重列会保留 Mock 调参状态且不重建；文件实际重建、内容或布局变化后会重新加载并重置为默认调参值；超过 f64 精确整数范围（2^53）的 U64/I64 输入无论写成整数、小数/指数形式还是缩放后的 raw 值都会明确拒绝，而不是静默舍入。由于 serde_json 可能在守卫看到数字前就把接近 2^53 的十进制 `.0` 字面量预先舍入，U64/I64 的浮点形式 JSON 输入仅在绝对值小于 2^50 时接受（更大的精确整数请用整数字面量）；Mock 阶跃始终驱动 `g_motor_ctrl.foc[0].target_iq`，显式指定其他 `step_variable` 会拒绝。Mock 阶跃的 `step_baseline`（默认 `0`）同样按声明类型与工程调参范围校验，并真正作为阶跃前目标样本及被控对象初始目标值，不再内部静默写回 0 而绕过工程范围。Mock 阶跃的基线与 `step_target_iq` 还必须是当前 `iq_pid.ki` 下物理可保持的工作点且位于模拟对象 ±15 A 物理电流域内：`ki > 0` 时平衡条件为 `|0.85 × 取值 / ki| ≤ 2`，`ki == 0` 时仅零电流工作点可保持，负值或非有限的 `iq_pid.ki` 会被拒绝。不可达的基线或目标会在任何目标写入或模拟对象复位之前被拒绝；工程调参包络与声明标量类型仍同时生效。`--config` 遵循 `probe_rs.enable_rtt`（省略时默认 `true`，仅显式 `false` 才关闭）；硬件 `export_perfetto_trace` 还要求启用 RTT 且完整的最坏情况 RTT 控制块跨度（16,344 字节）位于已验证安全 SRAM，否则 fail-closed。硬件 MCP 会话目前不会自动重连；探针断连或目标复位破坏连接后请重启 MCP 服务。

---

## 硬件安全与前置条件

- **固件 ELF 必须与目标匹配。** 硬件模式加载/连接前必须具备 ELF 符号表；切换探针会清空旧的 Demo/符号表与监视变量；MCP `--chip` 在缺少 `--elf` 时拒绝启动。硬件连接期间 `list_firmware_symbols` 不能切换其他 ELF。ELF 热重载后，新版中缺失的符号会被标记为 stale 并停止轮询/写值。
- **在线写值有保护。** 在线写入仅允许已验证安全 SRAM，只读变量、项目声明的只读内存区域、非有限数值、不可逆 scale/offset、超出标量/位域范围以及超出项目/UI 调参上下限的值都会被拒绝；桌面端对滑块、枚举选项与 Bool 控件均发送该上下限，MCP `--config` 工具（含 Mock 阶跃）及 worker/transport 对显式传入的 `allowed_range` 强制执行。F32 边界仅容忍 raw 边界到其最近 F32（即 `try_from_f64` 产生的值，最多为较近一侧的半个 ULP，并换算到工程单位）的精确量化距离；非缩放整数与 F64 零容差，缩放类型仅有最多 1 f64 ULP 的算术舍入余量。无调参范围的直接 U64/I64 写保留精确 typed 整数；大整数若带缩放或范围检查则 fail-closed，桌面读回精确比较 typed 值。对于 identity-scaled（`scale = 1`、`offset = 0`）的桌面 U64/I64 变量，界面提供独立的精确十进制输入框，发送精确 typed `Unsigned`/`Signed` 值，并将显式范围按整数 ceil/floor 精确比较，因此大于 2^53 的值无需经 f64 舍入或附加冗余浮点范围即可调参；带缩放的 64 位桌面变量仍走 f64 路径并明确拒绝大于 2^53 的值。排队写值若在 ELF 热重载期间发现监视身份已变化或消失会被取消。桌面写入收到 ACK 后还会做一次单变量强类型读回校验，读回失败/不匹配会报告“目标可能已写但未验证”。位域写使用非原子 RMW，对标准及自定义外设/PPB 地址一律拒绝；请勿对有写 1 清零位或读副作用的外设寄存器使用位域 RMW。项目 `memory_regions` 是受信设备描述，请勿把外设/PPB 地址声明为 SRAM。
- **探针失联、恢复与独占。** 物理探针拔出或目标复位导致全部读块连续失败后，I/O 线程会将连接标记为丢失并按退避策略重新枚举探针、重新 attach 与挂接 RTT；界面显示 `Reconnecting…` 并提供手动 Reconnect/Disconnect。如果仅是目标复位使 RTT read 指针回零/控制块失效（`ReadPointerChanged` 或 ControlBlockCorrupted），后端会丢弃旧通道，按当前 `_SEGGER_RTT` 地址重挂而不必等待全部 SWD 读取失败；恢复/失败会写入日志。ELF 提供精确地址时只接受该控制块，精确地址失败按退避重试而不会用 RAM 扫描命中旧残留块；只有未知地址时才自动扫描。`probe_rs.enable_rtt` 省略时默认启用（仅显式 `false` 关闭）；桌面传输在启用 RTT 但 ELF 不含 `_SEGGER_RTT` 时，可先尝试已缓存地址提示，失败后再做全 RAM 扫描；MCP 硬件服务更严格：此时直接禁用 RTT 并记录原因（`export_perfetto_trace` 明确报错，capture 与调参仍可用），绝不扫描。若 ELF 中存在 `_SEGGER_RTT` 符号，则保守要求完整的最坏情况 RTT 控制块跨度都位于安全 SRAM/工程内存内：默认 3 上行+3 下行布局为 216 字节，但 probe-rs 可能按 ELF/固件头部声明的合法通道数读取最多 510 个通道描述符，故保守要求 24 + 510 × 32 = 16,344 字节。地址未通过安全 SRAM/工程内存分类或剩余空间不足时视为不可信：桌面端显示明确安全提示并禁用 RTT，随后继续连接但不启用 RTT，绝不降级为全 RAM 扫描；ELF 热重载时仍不带 RTT 重连而不会切到自动扫描，并保留 STOP 暂停状态；MCP 硬件服务则在启动时直接报错拒绝，不继续连接或扫描。ELF 热重载会更新地址，即使地址不变也使旧 RTT 通道描述符缓存失效。RTT 按通道号而不是 Vec 下标选择，因此只配置 Up-Ch1 的固件仍把 Tier-3 数据送入 `sdk_bytes`。Ch1 使用有界批量 drain 并在高轮询率下节流。worker 关闭有界等待，即使 aux 队列满也不会永久阻塞；正常路径及时退出。`ProbeRsBackend` 在构造时、执行 open/attach 之前就按物理探针预占租约，spawn 失败或后端释放时归还；自动重连固定到首次实际连接的物理探针，不会静默换到另一只探针后继续遗留旧槽位。硬件的 key 是物理探针身份（VID/PID/接口/序列号，而不是配置的芯片目标或显示名）；若卡在 probe-rs 同步调用中的旧 worker 超过 500 ms 有界 Drop 等待，槽位保持 detached 标记。`TransportWorkerHandle::spawn` 对同一物理探针上重叠的 active 或 detached 会话返回 `WouldBlock`，桌面端将 spawn 错误显示为 toast；另一只物理探针仍可连接，同一探针上不会重叠第二个会话或累积 worker。独占同时跨协作的多个 SwdScope 进程生效：按物理探针 key 的 SHA-256 哈希持有 advisory OS 级租约，在打开探针前获取，同一会话的 probe 与 worker 角色共享，直到最后一个角色释放或进程退出（崩溃时由内核自动释放，不依赖 PID 文件）。Windows 使用 `Local\` 会话命名空间中的命名内核信号量：它不是文件系统产物，同一登录会话中的桌面与 MCP 进程共享，其他 Windows 会话中的进程不会与其竞争。Unix 使用每有效 uid 私有目录（`/run/user/<uid>` 若通过私有运行时目录校验，否则为带 sticky/owner 校验的 `/tmp`）中、通过 `openat`+`O_NOFOLLOW` 打开的常规锁文件并加 advisory `flock`；目录经 owner/uid 校验并置为 0700，锁文件校验为本 uid 所有的常规文件，路径仅由 `geteuid()` 推导，绝不读取 `TEMP`/`TMP`/`HOME`/`USER`/`XDG_RUNTIME_DIR`/`SWDSCOPE_LEASE_DIR`。Unix 锁文件刻意永不 unlink。第二个 SwdScope 进程收到 `WouldBlock`/明确错误，释放后可立即重连；该租约是协作式 advisory，不排斥不遵守租约的其他调试器、其他 Windows 会话或不同 Unix uid 的进程。租约创建/加锁失败会如实报错。阻塞中的 OS/USB 调用无法在进程内取消；若永久不返回，请重启应用。`set_speed` 被探针拒绝时连接直接失败并提示更换支持的速率，不再用旧速率冒充配置速率。
- **MCP 说明。** MCP 参数严格校验：未知/拼错的键和越界值返回 `isError: true`，不会静默忽略或钳制；自动采集会拒绝外设/未验证地址而不是发起有副作用的读取。硬件采集带 `step_target_iq` 时，会用 `step_baseline` 初始化并向 `step_variable`（默认在存在时使用 `g_motor_ctrl.foc[0].target_iq`，否则必须显式指定）写入目标值；无法解析时返回明确错误。非触发阶跃会先记录阶跃前样本；硬件无触发采集按墙钟截止并报告 `actual_duration_ms`/`actual_poll_rate_hz`。`Normal`/`Single` 未触发返回错误；`Auto` 回退会明确报告 `stats_basis: "untriggered_capture"`。`step_applied` 只在真正写入后为 true，阶跃指标以写入时刻相对触发快照定位。`write_variable` 仅当读回强类型值精确匹配才返回成功，否则报告“已发出但未验证/不匹配”；阶跃写成功后若后续采集读失败，错误信息会明确目标可能停留在新值。`export_perfetto_trace` 只允许写入 MCP 服务工作目录内的相对 `.pftrace` 路径，拒绝目录穿越、Windows 设备名/备用数据流，以及任何 symlink/junction/reparse 父目录；Unix 新建文件权限为 0600，不覆盖已有文件，写后再次核验真实路径与文件（若 Unix 纯标准库环境下父目录被本地并发进程重命名则明确失败而不会虚假成功）；返回路径不带 Windows `\\?\` 内部前缀；未捕获到 Trace 事件或事件数超过导出上限时报错。Mock/硬件导出使用跨调用单调逻辑时钟，重复导出不会因时间基准重置而失败；普通文本日志不进入导出缓冲，不会因 RTT Ch0 刷屏无限占用内存。列出当前已加载的同一 ELF 是只读操作，不会重建 Mock 或清空模拟状态；仅同路径且内容指纹未变时保留调参状态，内容变化或文件被替换后会重建并重置 Mock 状态（默认参数）。Mock 只仿真匹配内置 FOC 布局的字段，任意自定义 ELF 中的其他变量读出为 0。`--config` 的 `probe_rs.enable_rtt` 会被尊重（省略或默认 `true` 启用，显式 `false` 禁用）；硬件 `export_perfetto_trace` 还要求 RTT 已启用且 `_SEGGER_RTT` 位于已验证安全 SRAM、同时覆盖完整的最坏情况 RTT 控制块跨度（16,344 字节），否则 fail-closed。硬件 MCP 会话当前没有自动重连，探针断线/目标复位导致连接失效后需重启 MCP server。
- **UART / 协议说明。** 加载 `protocol.yaml` 后串口切换为二进制帧解码，并应用其中的 `transport.baudrate`；若串口已打开，会先按新波特率重新打开再切换解码器。点击 **Unload protocol (Text mode)** 可恢复 Teleplot/CSV/日志文本解析。加载 Serial 工程后应用会保留持久的串口传输意图：关闭 UART 或端口异常断开不会把工程悄悄转成 Mock；按 **RUN**/**Connect** 会使用记住的串口、波特率和协议重新打开 UART，保存工程也会保留 Serial 传输。只有 **Try Demo** 或显式切换到其他探针才清除该意图。协议与工程 YAML 都会先通过下方“工程 YAML 校验与兼容性”所述的语法感知预检，再校验大小、字段、帧长、CRC 位置与未知字段（CRC 必须位于帧尾），并拒绝不可逆的零 scale。协议 `transport.type` 仅接受 `uart`（ASCII 大小写不敏感，首尾空白会 trim）；`device_timestamp` 至多一个，必须为 32 位无符号整数且 `scale > 0`、`offset >= 0`；只有精确的 `scale == 0` 才视为不可逆。可选 `framing.crc.endian: little|big` 只控制 CRC 字段本身的字节序（省略时沿用 `framing.endian`），用于表达大端字段 + 小端 Modbus CRC。打开期间端口/波特率控件会锁定；解码落后时桌面端停止把串口队列继续搬入无界 pipeline 命令队列，让有界串口读取队列按字节计数丢弃，避免内存无界增长。**STOP**（Pause）会同时暂停 SWD/Mock 与 UART/协议输入，暂停期间收到的数据会丢弃而不是进入缓冲，并禁用 **Follow Live** 复选框，避免它看起来仍在跟随暂停的数据；暂停期间所有在线写值请求会被明确拒绝并在界面显示回执，不会排队等到恢复后补写（若需继续调参，先点 **RUN** 恢复采集）。暂停期间待定的回绕候选会被无副作用丢弃，每个文本输入源也会丢弃待处理字节与未完成的半行缓冲，因此点 RUN 后不会把暂停前后的字节拼成虚假样本（CSV schema 在 Pause 期间保留）。传输/会话重置（session reset）即使发生在暂停期间也会被处理：重置 SDK/二进制时间与动态流时钟偏移，并重建每个来源的文本解码器，使新会话的 CSV 表头与首行不会被旧会话状态吞掉。写入队列有界（最多 256 条待处理写，latest-wins：同一变量只保留最新目标值，被替代的请求标记为 superseded），恢复后不会重放陈旧中间值。协议切换与重新打开 UART 会清空旧帧/旧捕获并重置动态 trigger/FFT/XY 绑定，Inspector 显示 framing errors、丢弃字节、SDK CRC 错误及序列丢包数。串口枚举通过 `try_list_serial_ports()` 显式返回错误而非伪装为空列表；读取线程暴露 `last_error`/`is_running` 供诊断，异常读取断开原因会保留。UART/协议动态通道可用于绘图、FFT、CSV 导出、触发源与 XY 输入；动态通道上限 32，**Clear** 会释放动态通道名称、ID 与 `TimeSeriesStore` 缓冲（每个旧通道约 1 MiB），反复清空不再累积内存（切换协议同样释放）。日志（2,000）、原始帧（500）、Trace（20,000）都是有界滚动历史，界面显示淘汰计数和截断警告，Perfetto/CSV 导出会说明只包含当前保留窗口。CSV 导出每个快照窗口最多复制 200,000 个样本，随后推进时间游标并依次合并多个窗口，因此较大的保留范围会跨多个窗口完整导出，而不是在总计 200,000 处截断；并发导出到同一路径会串行执行，每次都在目标目录创建独占临时文件，经 flush/`sync_all` 后原子替换，失败会清理临时文件。Unix 下临时文件与最终导出文件都以 0600 权限创建；Windows 下文件继承目标目录的 DACL（不显式构造 DACL），因此敏感导出请选择私有目录。导出是当前保留数据的最佳努力快照，已被淘汰的样本可能缺失，界面会说明覆盖范围而不会暗示是无损采集。零配置文本/CSV 输入在没有活动 schema 时，仅隐式接受时间优先表头或简单的纯标识符 generic 表头；其他非时间 generic 表头与复杂名称必须使用显式 `# columns:`/`# header:` 指令或 `reset_csv_headers()`；已有 schema 后只有显式指令/重置才能切换；超过 16 KiB 的文本行会被丢弃，含控制字符的表头会被拒绝。库与桌面 CSV 导出都会把通道名中的 CR/LF 归一化为空格、空名称或仅含空白的名称替换为 `channel_<从1开始的列号>`、对电子表格公式前缀加单引号，并把非有限信号单元格写为空。每个文本输入源使用独立的 `TextStreamDecoder` 与 per-source pending 字节（不宣称硬字节上限）；只有真实主机时间形成严格为正的窗口时，才按该主机窗口推进有界前缀（空闲后窗口上限 0.25 s），其余字节保留待后续窗口处理；无时间戳行分布在该窗口内并封顶于窗口末端，解析输出时间戳非递减（封顶处允许并列），而环形缓冲区存储仍强制时间戳严格递增。magic-header/fixed-length 失步扫描使用无拷贝切片校验、查表 CRC 与按输入字节计费的 CRC 工作量预算（输入 512× 放大、单次 burst 最多 16 MiB byte-work）；tokens 用尽时解码器停在候选处保留未扫描字节，等后续 feed 继续，而不是跳过候选丢帧，因此短同步字噪声前缀或 fixed 模式单次 CRC 错误不会吞掉或永久失步后续有效帧。只要仍存在被限流的待扫描积压，解码器还可按主机空闲时间每秒获得最多 4 个完整预算的 tokens；桌面管线每个循环 tick 都调用 `BinaryFrameDecoder::poll_idle`，因此接近 64 KiB 同步字 flood 后保留的有效帧无需更多 UART 字节也会被 emit（独立库调用方应在协议会话打开期间用单调主机时钟轮询 `poll_idle`）。超过 64 KiB 流缓冲的持续 flood 会被有界压缩：对 magic-header/fixed-length 帧，压缩保留未验证的头部候选（至多一帧长度）加尾部 3 帧长度的 tail 窗口，只丢弃中间部分；被移除字节计入 `bytes_discarded`/`bytes_compacted`，每次压缩递增 `buffer_compactions`，因此中间窗口内的真实帧可能丢失，但会被明确计数而不是静默忽略。3 帧 tail 窗口使一个完整最大帧外加大约 2 帧长度的尾垃圾（或两个完整尾帧）仍可在空闲轮询中恢复；若最后一个完整帧之后尾垃圾超过约 2 帧长度，该帧会被挤出 tail 窗口而不可恢复。COBS 对无分隔符的溢出片段没有可恢复边界，按 framing error 丢弃（计入 `bytes_discarded`/`framing_errors`）。32 位设备时间戳回绕/重启、sample/trace 共享 wrap epoch 与 C SDK 序号采用启发式协同：迟到低帧不会回退已确认的高 frontier。Binary 协议帧没有序号字段，因此回绕后 timer origin 区内 raw 向前推进的帧（同批次或主机经过时间很小）与原地前向 reboot 逐位不可区分，保守留在已建立的 epoch；只有 raw 后退式重启或显式 `reset_timing` 回到 epoch 0，主机时间证明的模 2^32 回绕则进入下一个 epoch。C SDK 的纯 trace 包同样没有序号字段，存在相同的前向 origin 歧义；sample 包带序号：重复当前 frontier 的相同 `seq` 与 raw 时间戳（所有 raw 区间）会被当作当前 epoch 的重复包，真实 reboot 若在该 frontier 产生相同 `seq` 与 raw 值也与该重复包不可区分并留在已建立 epoch。自然回绕与重启的区分还依赖主机经过时间覆盖、序号证据以及有界确认/lookahead，因此其他 origin 区间或大幅跳变仍可能明确不可区分，保守留在已建立 epoch（或做安全钳制/暂存等待确认），而不是猜测。弱前向 origin 重启候选若随后遇到同样大幅 raw 跳跃的旧流，也属于本质不可区分情形：候选自证后解码器优先采用新 origin，并将此作为明确记录的启发式取舍。此处不再重复旧的固定阈值；当前启发式边界与明确不可区分情形以协议模块注释与测试为准。暂停输入会丢弃待定候选且不产生副作用；重连重置时钟会话。时间戳消歧依赖主机单调经过时间：没有真实 host elapsed 的恒定时间/离线批量回放在跨多个回绕周期的极端序列中可能把跳变帧归到相邻 epoch。已知会话重建请调用/触发 `reset_timing`（桌面端重连自动触发）。
- **采样/FFT 注意。** FFT 假设采样在窗口内均匀间隔，并使用不超过 16,384 点的最大 2 的幂后缀窗口（至少 16 个样本）。`compute_fft_spectrum` 先检查采样质量：以稳健中心间隔（排序后 `dt` 的中间一半均值，即两端各去 25%）为基准，统计相邻 `dt` 的去尾 spacing 比（`p90/p10`）与停顿超额（间隔 ≥1.9×中心间隔的额外时间占 span 的比例）。出现以下任一情况将直接拒绝并返回无频谱：`p90/p10 > 1.5`（但中心间隔 ≥0.5 ms、`p90−p10 ≤2 ms` 且平均间隔与中心间隔偏差 ≤8% 的低速有界抖动除外）、平均间隔相对中心间隔的偏差超过 8%、最大单间隔超过中心间隔的 16 倍、停顿超额超过 span 的 4%，或系统性纯两级宽幅交替（不到 20% 的间隔落在中心间隔 ±5% 内、p10/p90 中点 ±15% 谷区内的间隔不到 10%，且 `p90/p10 > 1.515` 或 `p90−p10 > 1.25 ms`）；填满该谷区的连续多级抖动按有界抖动提示处理，不误判为两级缺样。可接受的频谱若 `p90/p10 > 1.25` 或停顿超额超过 span 的 2%，会标记 `non_uniform` 并给出 `spacing_ratio = 最大间隔 / 中心间隔`，界面显示警告；孤立的小幅 OS 调度抖动可被容忍，健康的 2 kHz Demo 仍能计算 FFT。调用方可用 `check_fft_sampling(timestamps)` 获得同一窗口的质量判定（即使 `compute_fft_spectrum` 返回 `None`）；非有限或非递增时间戳会标记 `non_uniform` 且 `spacing_ratio = +∞`。这不是精确的丢包计数器。`dominant_freq_hz`/`peak_freq_hz` 是启发式 bin 峰值检测（对齐到最近 FFT bin，不做 sub-bin 插值，排除 DC），不是纯音/抗噪声分类器：`N ≤ 32` 时应用严格的单正弦窄带纯度门（拟合能量 ≥99.8%）以拒绝有色噪声误报（也可能抑制纯度不足的含噪小 N 信号）；`N > 32` 时直接使用中心间隔/MAD 阈值，因此强有色低频噪声（正 rho 的 AR(1)、pink 或 brown 噪声）仍可能被报告为 dominant peak。特殊 Nyquist 校正更严格：对所有 `N`，联合最小二乘模型（常数 + 交替 Nyquist 分量 + 一个较低频正弦）须达到 R²≥0.998，且拟合出的 Nyquist 幅度至少比低频分量高 1%（近乎为零的交替残差也接受）。因此低频占优的混合信号不会被改名为 Nyquist：`N > 32` 回退到最强的非 Nyquist 加窗 bin，小 `N` 可保守地抑制该峰。该单伴音模型不承诺解析更强的伴音或多个伴音；有色噪声也不会仅因交替投影较大就触发校正。MCP `stats.<variable>` 同时返回 `fft_sampling_non_uniform`（`true`/`false`，少于 16 个样本时为 `null`）与 `fft_sampling_spacing_ratio`，以及 `dominant_freq_hz`/`dominant_freq_mag`；质量门拒绝时两者在 JSON 中为 `null`（不是缺省/省略，也不是默认数值），否则仍只是启发式估计。把 dominant peak 用于 PID 调参时需谨慎：应结合时域波形验证，不要在高抖动 SWD 轮询或窄带有色噪声下将其当作精密频率计或纯音证据。常量/纯直流输入不会产生虚假主频（仅返回 0 Hz 直流分量）；极大有限值导致派生频谱非有限时返回无频谱而不是 NaN。CSV 导入支持带引号字段、空信号单元格与稀疏行；GUI 与库 CSV 导出均使用所有通道真实时间戳的并集时间轴，不在其他通道的时钟上插值，数值采用可往返的浮点格式。
- **构建前置条件。** 需要 Rust **1.96 或更新版本**（由工作区 `rust-version` 强制；锁定图中的传递依赖 `parlance 0.1.2` 声明 MSRV 1.96）。Windows 需 MSVC Build Tools（`hidapi` 编译需要 C 编译器）；Linux 需 CI 中列出的 libudev、X11/xkbcommon 与 OpenSSL 开发包，以及可用的 OpenGL/EGL/Vulkan 图形驱动（托管的 CI runner 镜像提供图形开发库）；请安装下方 probe-rs udev 规则；`rfd` 使用 xdg-desktop-portal 后端，不依赖 GTK3。没有匹配的硬件与固件时无法验证真实探针链路；CI 与本地回归覆盖单元/集成测试、Mock 端到端采集、CLI 基准与 C SDK 严格编译检查。

### C SDK 输出 Sink 示例

以下示例展示完整的单翻译单元实现。`SWDSCOPE_IMPLEMENTATION` 只能在一个 `.c`/`.cpp` 中定义；其它源文件若需要调用 `swdscope_trace_register` 等函数，只定义输出 sink 并 include 头文件、**不要**再次定义实现宏。

```c
#include "SEGGER_RTT.h"

#define SWDSCOPE_IMPLEMENTATION
#define SWDSCOPE_USE_SEGGER_RTT
#include "swdscope_target.h"

static uint8_t rtt_up1[8192];
extern uint32_t dwt_us(void);
extern float i_a, i_b, angle;

void app_init(void) {
    SEGGER_RTT_Init();
    SEGGER_RTT_ConfigUpBuffer(SWDSCOPE_RTT_CHANNEL, "SwdScope", rtt_up1,
                              sizeof(rtt_up1), SEGGER_RTT_MODE_NO_BLOCK_SKIP);
}

void control_isr(void) {
    SWDSCOPE_CAPTURE(dwt_us(), i_a, i_b, angle); /* Up-Channel 1，20-50 kHz */
}
```

自定义输出 sink 必须在定义 `SWDSCOPE_IMPLEMENTATION` 的同一编译单元、include 之前定义 `SWDSCOPE_WRITE_BYTES(ptr, len)`，并且返回实际写入的字节数。以下为示意骨架，平台写入函数需由固件提供：

```c
#include <stddef.h>

extern size_t platform_uart_try_write(const unsigned char *ptr, size_t len);

static size_t swdscope_custom_sink(const unsigned char *ptr, size_t len) {
    /* 返回 0..len 的实际写入字节数；非阻塞全写或全丢，不做部分重试。 */
    return platform_uart_try_write(ptr, len);
}

#define SWDSCOPE_IMPLEMENTATION
#define SWDSCOPE_WRITE_BYTES(ptr, len) \
    swdscope_custom_sink((const unsigned char *)(ptr), (size_t)(len))
#include "swdscope_target.h"
```

返回 `void` 的常见 UART 发送函数不能直接作为 `SWDSCOPE_WRITE_BYTES`：SDK 依赖返回值判断整帧是否全部入队，部分写入记为丢帧。Trace 宏、RTT 前置头文件与离线内部环形缓冲测试的完整说明见 [`target-sdk/c/swdscope_target.h`](target-sdk/c/swdscope_target.h) 顶部注释。

C11 构建使用原子序列号、ring 的原子 head/tail/丢弃计数（配 acquire/release fence）及 SEGGER RTT 带锁写接口；C99 保留 volatile 字段与 barrier。原子计数避免数据竞争，但**不保证**抢占上下文之间“取号到写入线上”的顺序。C99 或 C11 固件若会从多个执行上下文调用 SDK，都必须用真实临界区实现 `SWDSCOPE_LOCK()`/`SWDSCOPE_UNLOCK()`，把取号和 sink 写入一起包住；默认空实现只适用于单一 ISR 上下文。Ring 容量要求为 2 的幂，并在 C99/C11/C++ 下做编译期检查。

### 项目 `memory_regions` 格式与示例

`memory_regions` 是受信设备的内存安全描述，位于工程 YAML 顶层。每个区段使用半开区间 `[start, end)`（`end` 不包含），`start`/`end` 为 64 位整数（可用十进制或 `0x` 十六进制），`kind` 只能是 `sram`、`flash`、`peripheral`、`private_peripheral_bus` 或 `unknown`，`writable` 为布尔值：

```yaml
name: My STM32G474 project
poll_rate_hz: 2000
memory_regions:
  - name: SRAM
    start: 0x20000000
    end: 0x20020000      # 不包含；示例边界，请按实际芯片 SRAM 划分修改
    kind: sram
    writable: true
  - name: Flash
    start: 0x08000000
    end: 0x08100000      # 不包含；示例边界
    kind: flash
    writable: false
  - name: USART1
    start: 0x40013800
    end: 0x40013C00      # 外设区段用于显式拒绝，绝不能声明成 sram
    kind: peripheral
    writable: false
```

- 自动读取只会进入**完整包含**在显式 `sram` 区段内的块，或完整包含在显式只读 `flash` 区段内的精确宽度块；`peripheral` 与 `private_peripheral_bus` 始终拒绝。
- 一旦提供非空 `memory_regions`，内置的 `0x2000_0000..0x4000_0000` 默认 SRAM 回退即被禁用，未覆盖地址都视为未知并拒绝；CCM/DTCM、非 Cortex-M 或自定义链接布局都必须在可信工程里显式列出。
- 区段必须 `start < end`；不同 `kind` 的区段不得重叠。同一种 `kind` 可以重叠（例如在可写 SRAM 内声明只读子区间）。声明前务必核对芯片参考手册；把外设/PPB 误写为 `sram` 会破坏这一信任边界。

### 工程 YAML 校验与兼容性

工程文件（`swdscope.yaml`）和协议文件（`protocol.yaml`）均作为 UTF-8 YAML，由维护中的 `yaml_serde`（底层为纯 Rust libyaml）解析。校验与反序列化前只会剥离一个可选的前导 UTF-8 BOM，包括含多个键的文档。顶层、trigger、channel、memory_region 以及每种 transport 变体都拒绝未知字段；无字段的 `kind: mock_foc_motor` 同样严格校验，但序列化仍保持紧凑形式。

在物化任何类型值之前，`validate_yaml_text_safety` 驱动 libyaml 的真实解析器事件流并拒绝任何 YAML alias 事件。**不支持 YAML anchor/alias 与 merge key，请内联重复值。** 只有 anchor 而没有 alias 时不会产生展开，允许使用。该判定依据解析器事件而非文本扫描，因此注释、单/双引号标量、普通标量及字面/折叠块标量中的 `&`、`*`、`[` 和引号都只是数据，不会误拒；CR-only、CRLF、LF 与 Unicode NEL 换行均由解析器正确处理。映射/序列的集合嵌套（flow 或 block）最多 128 层；单次配置输入在整个事件流上累计最多 1,000,000 个解析事件（多文档输入共用这一个预算，不是每个文档各有一份限额）。工程 `swdscope.yaml` 通过有界读取器限制为最大 8 MiB（8,388,608 字节），`protocol.yaml` 最大 1 MiB（1,048,576 字节），超出即拒绝。这些检查只限制 YAML 语法与物化放大，类型化取值范围限制仍然生效。

空的工程 `swdscope.yaml`、仅含注释的文件，或只含一个可选前导 UTF-8 BOM 的文件，目前会被 serde 接受为默认 `ProjectConfig`（Mock FOC 传输、无通道、不会访问硬件或写入目标）。这是有意保留的现状，不属于安全漏洞：此类工程不请求任何特权。`protocol.yaml` 不适用默认文档行为，缺少必需字段时会被拒绝。

本 README 示例之外的项目字段约定：

- 工程 `name` 上限 256 字节。通道 `canonical_path` 必须非空且唯一，长度不超过 512 字节；通道 `alias` 最多 256 个 UTF-8 字节、`unit` 最多 64 个 UTF-8 字节；路径与标签中拒绝控制字符。工程 `ui_layout` 上限为 1 MiB。
- 通道 `tune_min`/`tune_max` 可选，但必须成对给出有限值且满足 **`tune_min < tune_max`**；半指定或零宽范围都会被拒绝，不会生成失效或含糊的滑块。`tune_step` 若存在必须有限且大于 0。工程校验、桌面应用与 MCP 强制同一严格范围规则。`tune_min`/`tune_max` 是应用变量 scale/offset 后的工程量纲边界。
- `trigger.source_path`、`fft_source`、`xy_x_source`、`xy_y_source` 是可选且持久化的通道引用（后三者接受符号 canonical path 或动态通道 `proto:<name>`），长度上限 512 字节。未设置的分析绑定在 YAML 中省略，旧工程读取时默认为 `None`；动态绑定在断连/会话重置时转为待定绑定，在对应名称的通道于新 pipeline 被发现后才按名称恢复（显式编辑/取消或新建工程会清除，保存工程时保留待定选择），不会把新 pipeline 复用的动态 ID 误当成旧通道。
- `transport.kind: probe_rs` 接受 `probe_selector`、`chip`、`speed_khz`、`enable_rtt`。**`enable_rtt` 省略时默认 `true`**，只有显式 `enable_rtt: false` 才关闭。启用 RTT 但 ELF 不含 `_SEGGER_RTT` 时，桌面传输可先试缓存地址提示、失败后做全 RAM 扫描；MCP 硬件服务直接禁用 RTT 并记录原因（绝不扫描；`export_perfetto_trace` 明确报错并给出该原因，capture 与调参仍可用）。若 ELF 声明 `_SEGGER_RTT` 但地址不在已验证安全 SRAM/工程可信内存内，或完整的最坏情况 RTT 控制块无法整体落在该安全区内，则视为不可信（默认 3+3 布局 216 字节；最坏合法通道头部为 16,344 字节，即 24 + 510 × 32）：桌面端显示明确安全提示、禁用 RTT，继续连接但不启用 RTT，绝不退化为全 RAM 扫描，ELF 热重载时仍不带 RTT 重连（保留 STOP 暂停状态）而不会改为自动扫描；MCP 硬件服务在启动时直接 fail-closed 报错拒绝，不会继续连接或扫描。ELF 给出已验证的精确地址且覆盖该最坏情况控制块跨度时，该会话只接受该地址区域。
- `transport.kind: serial` 保存 `port`、`baudrate` 以及可选的 `protocol_yaml`；`transport.kind: mock_foc_motor` 不需要字段。探针 selector 与串口端口名上限为 256 字节。相对 `elf_path`/`protocol_yaml` 引用只相对工程文件所在目录解析。

---

## 快速开始

### 安装发布包

带版本标签的发布（`v0.2.0` 起）提供 Linux x86-64、Windows x86-64 与 macOS Apple Silicon 独立可执行文件压缩包，并附带 SHA-256 校验文件。解压后直接运行 `swdscope`（Windows 为 `swdscope.exe`）即可，包内同时包含 C SDK、示例工程、README 和许可证，无需安装 Rust 工具链。Linux 产物固定在 Ubuntu 24.04 runner 上构建，要求 glibc 2.39 或更新版本；旧发行版请从源码构建。CI 包含 Linux 发布包 dry-run；发布工作流也支持在任意分支手动触发（不发布）以检验三平台完整打包；若手动触发时设 `publish: true`，必须同时提供与 `v<Cargo 版本>` 完全一致的 `release_tag`（如 `v0.2.0`），tag push 发布则使用推送的 tag；若同名 tag 已存在，其指向的 commit 必须与本次运行的 `GITHUB_SHA` 完全相同，否则发布作业拒绝继续，避免把新提交的产物挂到旧源码标签上。Windows CI 用 MSVC 编译 C SDK（Linux/macOS 用严格 C99/C11）。当前工作流默认产物未购买商业代码签名证书，也**不包含任何签名或公证步骤**：Windows SmartScreen 会警告未知发布者；macOS Gatekeeper 通常会在未公证时直接阻止从浏览器下载的 arm64 包运行（请从源码构建或使用独立签名的构建，不要绕过 Gatekeeper）。首次使用前请校验 SHA-256；正式商业分发前必须自行实现并配置签名/公证（Windows `signtool`、macOS `codesign` + `notarytool`）再发布。自动化 CI 没有真实探针/开发板，RTT 复位恢复/重挂、实际 SWD 吞吐、不同探针的重连路径及 detach 后旧 worker 的并发重连边界仍需硬件在环冒烟测试后才能作为 GA 发布依据。

### 运行时依赖、校验与解压

发布包从 [GitHub Releases](https://github.com/Harrison-1eo/SwdScope/releases) 获取；文件名形如 `swdscope-v0.2.0-x86_64-pc-windows-msvc.zip`、`swdscope-v0.2.0-x86_64-unknown-linux-gnu.tar.gz` 或 `swdscope-v0.2.0-aarch64-apple-darwin.tar.gz`，每个压缩包旁有同名 `.sha256` 文件。包内包含 `THIRD_PARTY_NOTICES.md` 与第三方/字体许可证全文。

**运行环境：**

- **Windows x64**：需要 x64 Microsoft Visual C++ Redistributable 2015–2022（至少提供 `VCRUNTIME140.dll`；受支持的 Windows 通常已内置 UCRT）。若双击或 PowerShell 启动提示缺少 `VCRUNTIME140.dll`，请安装微软官方 `vc_redist.x64.exe` 后重试。只运行发布包不需要 Rust 或 MSVC 工具链。Release GUI 构建使用 Windows GUI 子系统，诊断输出写入 `%LOCALAPPDATA%\SwdScope\logs\swdscope.log`（可用 `SWDSCOPE_LOG_FILE` 覆盖）；即使 tracing 没有产生事件，启动标记与未捕获 panic 诊断也会追加写入该文件。默认 tracing 过滤器为 `info`，可用 `RUST_LOG` 覆盖。
- **Linux x86_64**：需要 glibc 2.39+、`libudev.so.1`（Debian/Ubuntu 包名 `libudev1`）以及可用的 Vulkan、EGL 或 OpenGL 驱动；虚拟机/远程桌面可使用 Mesa 软件驱动（例如安装 `mesa-vulkan-drivers`）。串口探测依赖 udev；原生文件选择对话框使用 `xdg-desktop-portal` 后端（本版本默认的 `rfd` 特性不链接 GTK3）。CI 的 `ldd` 检查只确认动态库链接完整，不验证具体 GPU/桌面会话。
- **macOS Apple Silicon**：当前发布 `aarch64-apple-darwin`（需要支持 Metal 的 macOS；不提供 Intel x64 产物）。发布包未签名/未公证；在配置受信任的签名/公证之前，请从源码构建或使用独立签名的构建，不要绕过 Gatekeeper。

**校验 SHA-256（在下载目录执行）：**

```bash
# Linux
sha256sum -c swdscope-v0.2.0-x86_64-unknown-linux-gnu.tar.gz.sha256

# macOS
shasum -a 256 -c swdscope-v0.2.0-aarch64-apple-darwin.tar.gz.sha256
```

```powershell
# Windows PowerShell
$file = ".\swdscope-v0.2.0-x86_64-pc-windows-msvc.zip"
$expected = ((Get-Content "$file.sha256" -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
$actual = (Get-FileHash $file -Algorithm SHA256).Hash.ToLowerInvariant()
if ($actual -ne $expected) { throw "SHA-256 mismatch for $file" }
```

**解压并启动：**

```bash
# Linux：以 Linux 包为例，先创建目标目录
mkdir swdscope && tar -xzf swdscope-v0.2.0-x86_64-unknown-linux-gnu.tar.gz -C swdscope
./swdscope/swdscope --version
./swdscope/swdscope --demo

# macOS：不建议直接运行从浏览器下载的未签名归档。
# 请从源码构建（`cargo run --release --locked --bin swdscope -- --demo`），
# 或等待受信任的 Developer ID 签名并公证的产物。
```

```powershell
Expand-Archive .\swdscope-v0.2.0-x86_64-pc-windows-msvc.zip -DestinationPath .\swdscope
.\swdscope\swdscope.exe --version
.\swdscope\swdscope.exe --demo
```

归档二进制不会自动加入 `PATH`。下文示例直接写 `swdscope` 时，请先把解压目录加入 `PATH`，或改用可执行文件的绝对路径（例如 `C:\Tools\SwdScope\swdscope.exe`）。MCP 客户端配置中的 `"command": "swdscope"` 也遵循同一规则：未加入 `PATH` 时请填写 `swdscope.exe` 的绝对路径。`--version` 与 `--headless-bench` 不打开图形窗口；若 GUI 启动失败，请在终端直接运行 `--demo` 查看图形后端/驱动错误。Linux 串口访问还需按发行版配置 udev 规则，否则只能看到无权限或空设备列表。

也可以从源码安装：

```bash
cargo install --path crates/swdscope-app --locked
```

### 启动桌面工作台（虚拟 FOC 电机 Demo 模式）

```bash
cargo run --release --locked --bin swdscope -- --demo
```

### 加载示例工程与 ARM Cortex-M4 ELF 固件

```bash
cargo run --release --locked --bin swdscope -- --config examples/mock_foc_motor/swdscope.yaml
```

工程 YAML 内的相对路径 **只** 相对于该 YAML 所在目录解析，绝不会在同名文件存在时回退到进程当前目录；绝对路径按原样使用。保存工程时，位于工程目录下的引用会写成可移植的相对路径。缺少有效 `elf_path` 的硬件工程会被拒绝，绝不会使用 Demo 符号表连接。

### 运行无头全链路基准测试（三线程管线 + 200 万点 LTTB + FFT + Perfetto）

```bash
cargo run --release --locked --bin swdscope -- --headless-bench
```

### 启动 AI 闭环调参 MCP Server (`swdscope --mcp`)

```bash
# 使用内置虚拟 FOC 电机直接体验 AI 自动整定 PID：
swdscope --mcp

# 连接真实物理目标板（如 STM32G474）：
swdscope --mcp --elf build/firmware.elf --chip STM32G474RETx

# 或复用工程配置（ELF、探针、芯片、速率与自定义 memory_regions）：
swdscope --mcp --config swdscope.yaml
```

硬件 MCP 模式必须同时提供 `--elf`（匹配的已链接固件 ELF）与 `--chip`，或通过 `--config` 提供包含硬件 transport 的工程；Mock 模式（`swdscope --mcp`，或无 `--chip` 的 `--elf <file>`）驱动虚拟电机。非 Cortex-M 目标需通过 `--config` 的 `memory_regions` 声明可信 SRAM/Flash。

MCP 客户端配置示例。`command` 与 `args` 由 MCP 客户端解析，其工作目录通常不是仓库或归档根目录；请把占位符替换为绝对路径（Windows 路径作为 JSON 字符串时需正确转义反斜杠）：
```json
{
  "mcpServers": {
    "swdscope": {
      "command": "<ABSOLUTE_PATH>/swdscope",
      "args": ["--mcp", "--elf", "<ABSOLUTE_PATH>/examples/mock_foc_motor/foc_motor.elf"]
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

第三方组件与内嵌字体许可证全文见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
