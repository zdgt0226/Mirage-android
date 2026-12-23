# Mirage-Android Agent Collaboration Guidelines

## 1. 独立技术审查与实证评估规则 (Critical Evaluation & Evidence Rule)
* **核心原则**：任何未经实证的技术假设——无论来自用户反馈、历史文档、子 Agent 还是自身推理——都可能存在偏差，必须以**源码、协议规范与实测数据**为准。
* **执行准则**：
  1. 面对故障归因、性能优化建议或协议改动时，**先核查本仓库与上游源码并做边界推演**（RFC 协议规范、CIDR/路由拓扑、DNS 投毒与负响应边界、Smoltcp/Tokio 并发安全、跨平台/跨协议兼容性等），再给出结论并实施修改；若存在缺陷或误伤风险，主动指出并给出更稳妥方案。
  2. 区分**技术判断**与**明确的产品/风格需求**：对无技术风险的明确指示直接执行，不做无意义的反驳或拖延。

## 2. 交互规范 (Communication Protocol)
* **前缀规范**：面向用户的回复开头统一使用 `【操作说明】`（内部工具调用或代码块无需逐条重复）。
* **结论先行与透明汇报**：基于已验证的命令输出、源码位置与测试结果作答；未执行或受限的环境检查须如实说明，禁止凭记忆断言或虚构结果。

## 3. 参考资料与对照源码索引 (Reference Docs & Source Index)
* **按需查阅，以现行代码为准**：`docs/` 下的历史交接与提案文档体量较大且可能滞后于最新提交，**禁止动工前整篇预读浪费上下文**；仅在任务涉及对应领域时按需检索相关章节，并与当前源码及 `git log` 交叉核实：
  * 历史审计与多轮回归背景：[`docs/AUDIT_HANDOFF.md`](docs/AUDIT_HANDOFF.md)
  * UI 演进与布局方案：[`docs/UI_REDESIGN_PROPOSAL.md`](docs/UI_REDESIGN_PROPOSAL.md)
  * 内核/外壳职责边界与下沉方案：[`docs/CORE_OFFLOAD_PLAN.md`](docs/CORE_OFFLOAD_PLAN.md)
* **构建入口说明**：仓库自带 `android/gradlew`，但宿主机未配置完整 JDK 17 / Android SDK / Gradle 构建环境；官方 Kotlin 与 APK 构建统一在 systemd-nspawn 容器 `/var/lib/machines/android-builder` 内执行（详见第 7 节与 `scripts/build-android.sh`）。
* **本地对照源码**：本机若存在 `/opt/reference/meow-android` 或 `/opt/Mirage-rs`，比对时以实际源码为准；缺失本地副本的项目（如 `sing-box`）不得虚构其文件路径或实现细节。

## 4. 安全与防泄露规范 (Security & Endpoint Guardrails)
* **严禁硬编码与提交敏感信息**：禁止在仓库（源码、测试、示例、文档、环境变量默认值、提交说明）中写入真实服务器地址、节点链接、口令、密钥、个人测试设备序列号，以及发布签名材料（`android/keystore.properties`、`*.jks`、`*.keystore` 等）。
* **测试与文档占位规范**：测试与示例代码一律使用 RFC 文档专用保留地址（`203.0.113.0/24`、`198.51.100.0/24`、`192.0.2.0/24`、`2001:db8::/32`）或保留域名（`example.com`、`.example`、`.test`、`localhost`）。
* **真实参数传递规范**：需要连接真实服务器的测试或工具，真实参数仅允许经环境变量传入且**严禁设置任何公网默认值**（缺失时提示用法并以非零状态码退出）。
* **排障与日志脱敏**：真机抓包、读取设备配置（如 `shared_prefs`）、`logcat` 采样及实测报告中，严禁原样输出真实节点 IP/域名、口令或设备序列号。
* **CI 门禁与白名单纪律**：`bash scripts/check-no-real-endpoints.sh` 为硬门禁。`scripts/endpoint-allowlist.txt` 仅允许登记公认基础设施地址（如公共 DNS、标准元数据/探针 IP）并逐行注明用途；**严禁为绕过门禁将个人或私有测试节点加入白名单**。

## 5. 上游同步与版本真源规范 (Upstream Sync & Version Single-Source-of-Truth)
* **上游源码核实**：主协议实现位于 `/opt/Mirage-rs`。任何协议帧格式、加密握手、连接池或传输调优改动，动工前必须对照 `/opt/Mirage-rs` 源码核实，禁止凭记忆断言两端行为一致。
* **版本单一真源**：
  * 上游协议基线版本统一定义在 `native/mirage-core/src/lib.rs`（`UPSTREAM_PROTOCOL_VERSION`），Android 内核 crate 版本取 `CARGO_PKG_VERSION`，由 `native/mirage-jni/src/lib.rs` 组装供 `MirageNative.version()` 返回。
  * **严禁**解析 Markdown 文档（如 `SYNC.md`）固定行号作为运行时版本字符串，防止文案变更导致错误展示或泄露本机路径。
  * **跨进程展示**：`.so` 运行在 `:core` 独立进程，UI 进程严禁以本进程 `NativeLoader.getLoadedVersion()` 或旧硬编码作为主数据源；必须优先通过 AIDL `CoreController.getCoreVersion()` 获取运行时真实版本。
  * **同步联动**：每次升级或移植 `/opt/Mirage-rs` 协议改动时，必须同步更新 `UPSTREAM_PROTOCOL_VERSION` 与 `CoreInfo.builtin()` 兜底文案，并在提交说明写明上游基线版本。

## 6. 网络内核与跨协议边界铁律 (Network Core & Protocol Guardrails)
* **协议识别禁唯端口论**：协议过滤/拦截（如 `block_quic`）必须基于 RFC 载荷特征识别（如 QUIC Initial 须同时校验 `len >= 1200`、Long Header + Fixed Bit、合法版本号与包类型、DCID/SCID 边界），**严禁仅凭端口号（如 UDP 443）一刀切拦截**，避免误杀同端口 WireGuard 或自定义 UDP 协议。
* **双栈 Socket 地址族匹配**：所有直连 TCP/UDP 套接字绑定必须严格匹配目标 IP 地址族（IPv4 绑定 `0.0.0.0:0`，IPv6 绑定 `[::]:0`），禁止用 IPv4 套接字向 IPv6 目标发包（双栈 5G 下会导致 100% 失败）。
* **DNS 负响应与缓存边界**：直连 DNS 须正确处理合法负响应（`NXDOMAIN` / 无应答 `NODATA`）并做短时负缓存，避免无效域名探测阻塞至超时；网络切换或策略重载时必须清理缓存，且严禁缓存超时或投毒结果。
* **连接池状态机安全**：
  * 区分**冷池**（从未鉴权成功，保留连续失败熔断）与**已验证活跃池**（5G 切换/丢包导致的瞬态解密失败或 `TIME_SYNC` 超时不得触发长时间 `auth_pause` 冻结全网）。
  * 扩容或参数调整路径（如 `set_pool_size` 调大）必须显式唤醒补池任务，防止并发高峰下连接池饥饿。
* **JNI 与 AIDL 契约兼容**：
  * `ICoreService.aidl` 新增方法**只允许追加在接口末尾**，严禁重排或修改既有方法签名与序号。
  * 修改 `mirage-jni` 导出函数后必须核对 `libmirage_jni.so` 的 `Java_com_mirage_android_` 导出符号数与 `MirageNative` 声明及 R8 保留规则一致。

## 7. 修改流程、构建与验收门禁 (Change Workflow, Build & Acceptance Gates)
* **先定位、小步改、配单测**：按单一关注点拆小批次落地；凡涉及协议解析、路由/DNS 仲裁、连接池状态机、双栈绑定的改动，必须补充针对性单元测试覆盖正常与边界/防误伤场景。
* **分层必跑验证（改动涉及哪层即须全跑，全部通过方算完成）**：
  1. **Rust 改动**：在 `native/mirage-core` 与 `native/mirage-jni` 均通过 `cargo fmt --check`、`cargo clippy --lib -- -D warnings`、`cargo test --lib`。
  2. **原生库交叉编译**：按 `android/gradle/libs.versions.toml` 声明的 NDK 版本（当前 `26.3.11579264`）显式设置 `CC_aarch64_linux_android`、`AR_aarch64_linux_android`、`RANLIB_aarch64_linux_android`、`CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER` 后执行 `bash scripts/build-android.sh native`，禁止依赖失效的 `/opt/android-toolchain` 裸跑。
  3. **Kotlin / AIDL / 资源改动**：必须在 `/var/lib/machines/android-builder` 容器内完成 `bash scripts/build-android.sh apk`（或 `./gradlew :app:compileDebugKotlin :app:testDebugUnitTest --no-daemon`）编译验证。
  4. **APK 产物校验**：确认 APK 内含本次编译的 `lib/arm64-v8a/libmirage_jni.so`、JNI 导出符号数无异常漂移、保留 16KB 页对齐与 `minSdk` 兼容。
  5. **安全门禁**：每次交付或提交前必跑 `bash scripts/check-no-real-endpoints.sh`，要求 `0 命中`。
* **真机实测与防污染规则**：
  * 仅在用户要求实机验证或需要真机回归时操作设备；动态探测 `adb devices` 中状态为 `device` 的在线设备，多设备时显式传 `-s <serial>`，禁止硬编码私人设备序列号，且未经确认不得覆盖安装或改动设备现有配置。
  * 实机测试新包前，**必须先确认设备当前激活内核为 `builtin`**（核查 `shared_prefs/mirage_cores.xml` 或 UI 显示的运行时版本号），防止旧自定义 `.so` 覆盖导致测试结论失真。
  * 临时测试脚本与日志仅放 `/tmp` 或 scratch，测试结束后清理，严禁残留到仓库目录或输出真实节点信息。

## 8. 多 Agent 与 `pi` 协作规范 (Multi-Agent & `pi` Delegation Protocol)
* **分工边界**：主 Agent 负责技术审查、根因定位、任务拆解、代码 diff 逐行复核、容器编包、真机回归与最终验收；`pi` 负责范围明确的编码实现、单测补充或只读调研。
* **串行与切片**：本机 `pi` 后端为单槽推理，**禁止并发派发多个重型 `pi` 任务**；单次任务限定 1–6 个相关文件，跨 Rust 与 Android 层时须拆成独立批次串行执行。
* **独立验收**：严禁直接采信子 Agent 自报的“已完成/已通过”；主 Agent 必须亲自检查 `git diff` 并执行编译、单测与安全门禁。

## 9. 版本控制与交付纪律 (Git & Release Discipline)
* **严格控制变更面**：只修改当前任务直接相关的文件，禁止顺手格式化或重构无关代码；交付前必须用 `git status --short` 核对变更清单。
* **提交与推送显式授权**：未经用户明确指令，不得执行 `git commit` 或 `git push`；推送前必须再次通过安全门禁并确认远端分支与账号。
* **构建变体区分**：`debug` APK 仅限本机联调与真机排障；对外分发或正式发布必须使用 `VARIANT=release` 及正式签名材料。
