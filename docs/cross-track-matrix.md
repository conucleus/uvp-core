# 两轨接受与机制对照矩阵

本文件是云轨（`uvp`）与链轨（`uvp-eth`）对同一份 Zhixu 定义在**编译接受域、身份模型与运行机制**上的唯一对照出处，由两轨共享的 `uvp-core` 单源维护。（注：协议内核不包含 `supplierType: dock` 与内核态 `dock_link`；`kind: Dock` 作为双轨共享的外围控制器规格，由 `uvp-core analyzeDock` 解析为 `uvp.dock.v1`，由链轨 `UVPDockSupplier` 与云轨 `uvp` 内置 Dock 模块执行。）

> **分类前缀说明**（凡存在两轨差异的行必须标出，无前缀 = 两轨同口径、无取舍差异）：
> - `〔范围裁决〕`：产品或架构范围上的取舍，非技术不可能，解除条件为协议演进。
> - `〔链物理〕`：区块链环境本身的物理限制（如区块时间戳、无求值超时、交易原子性）。
> - `〔gas/DoS 边界〕`：链上经济与防攻击上限，数值可随版本调整。
> - `〔实现不对称〕`：同一语义下两轨具体的工程实现方式不同（如错误码、去重键、时钟域或过滤容错）。

---

## 1. 两轨对照矩阵

| 语法/机制点 | 云轨（uvp） | 链轨（uvp-eth） | 跨轨后果 |
|---|---|---|---|
| `〔范围裁决〕` `spec.platform.type` / `.network`、秩序实例身份与逻辑指纹 | 秩序实例 ID 由云轨 apiserver 铸造 UUID；电路图逻辑指纹 `0x<64hex>`（`uvp:definition-fingerprint:v1`）**不包含** `spec.platform` | 秩序实例 ID 由链轨合约铸造 UUID（planId）；电路图逻辑指纹 `0x<64hex>`（`uvp:definition-fingerprint:v1`）**不包含** `spec.platform`，但 `spec.platform` 进入链轨 `planHash` 计算 | 秩序实例身份与电路图逻辑指纹解耦：同一份定义在云轨/链轨发布各自铸造独立实例 UUID，修改 `cloud` ↔ `blockchain` 或 `network` 不改变逻辑指纹；Dock 的 `from.zhixu`/`to.zhixu` 指向具体轨道铸造的秩序实例 ID |
| `〔范围裁决〕` `kind: Supplier` 注册对象 | 接受（云轨独有运行时注册对象，见 `uvp-cloud.md` §1） | 不存在该对象（供应商档案/KYC 属 Store 链下数据） | 链轨不消费 `kind: Supplier` YAML；供应商档案归链下 Store 管理 |
| `〔范围裁决〕` 供应商身份注册与 Registry 分工 | 云侧 `local` supplier registry 维护运行时对象与回调 handler | 唯一的 `UVPIdentityRegistry` 是无许可、无 owner、无状态机的链上身份注册表，仅记录永久 1:1 `SID ↔ account` 绑定（UUID SID 直接自注册或经 `SupplierRegistration` EIP-712/EIP-1271 代付自注册，无 `subjectId` 命名空间、无 `owner`/`registrar`）；plan 绑定、stage 指派与发信权均经 `accountOf` 解析且要求 SID 已注册（`isActiveSupplier` 检查 `_accountOf[sid] != address(0)`）。法务/合规背书与吊销由链下独立联邦 Store/CA 层与链上 `UVPComplianceAnchor` 承载，不参与核心状态机发信权 | 两轨身份底座不同：云侧靠运营方库内档案，链侧靠无许可 2 态 `UVPIdentityRegistry` 永久 1:1 绑定；联邦 Store 与 `UVPComplianceAnchor` 承载合规背书/吊销，不承担核心状态机发信权 |
| `〔范围裁决〕` 供应商状态模型 | 支持 `active` / `disabled` / `revoked`（云侧运行期状态机） | 链上仅 2 态（未注册 / 已注册永久生效）：`UVPIdentityRegistry` 无 `pending` / `suspended` / `revoked` 状态机且无 `revokeSelf`；合规背书与吊销正交分层在链下联邦 Store/CA 与链上 `UVPComplianceAnchor` | 云轨在运行期 registry 内置 3 态启停/吊销；链轨底层身份注册无许可且永久生效，合规信任与吊销与核心执行身份正交解耦 |
| `sendSignals` 裸信号名 | 接受 | 接受（编译为 `relation=current` 同单能力） | 两轨完全一致，无跨轨差异 |
| `sendSignals[].validWhen`（发射适格声明） | 接受（过滤档解析进 `admissions` 数组，入口求值不通过返回类型化非重试拒绝） | 接受（折叠为 AND 指令计划，其哈希随 signal capability 叶子进入 `capabilitiesRoot`；`submitSignal` 时按需携带 `capabilityProof` + `admissionInstructions` 经 `UVPHookEvaluator.evaluateAdmission` 求值，不通过 revert `SignalAdmissionRejected`） | 语法与静态校验两轨一致 |
| 无锚延时（`(~A)+5s`、`(~A \| B)+5s` 一类延时操作数含无正锚分支） | 编译期拒绝（`uvp-core` `Gate::Filter` 要求每个 `Delay` 操作数子树均具备正信号锚点，且 `OR` 各分支均须有正锚） | 编译期拒绝（同左；链上 `UVPHookEvaluator` 不重复运行 `UVPInstructionValidator`，绕过编译器手工构造的 plan 属 §2「手工 plan 作者自负」） | 两轨同拒：无锚延时由双轨共享编译期拒绝，无跨轨差异 |
| 阶段出生信号（`sendSignals[].trigger: true`） | 接受（`triggers` 投影进云产物；空 `order_id` + 出生信号建单） | 接受（标记 trigger capability 位进入 `capabilitiesRoot`；`submitSignal(orderId=0)` 校验 `capabilityProof` 出生新单） | 两轨同语义：出生信号是唯一 DSL 出生声明面 |
| 出生信号的出生适格（`validWhen`） | 接受（出生前按空订单上下文求值；不通过为类型化非重试拒绝） | 接受（创建订单前按空订单上下文求值；不通过 revert `SignalAdmissionRejected`） | 两轨同口径：出生写入与普通信号同过适格面 |
| `〔实现不对称〕` 出生订单号与幂等键 | 运行期由 `gen_random_uuid()` 随机生成 `order_id`；出生请求**必填** `fact_key`，按 `(zhixu_id, sender_id, fact_key)` 去重归并到既有订单 | 运行期由合约 `_newOrderId`（prevrandao/address/nonce 派生）生成 `orderId`；出生请求**必填** `idempotencyKey`，`usedTriggerKeys` 按 `(planId, submitter, signalId, idempotencyKey)` 四维去重 | 两轨都已改为「运行期生成订单号 + 出生必填显式幂等键」并按多维键去重（云轨 `(zhixu_id, sender_id, fact_key)` vs 链轨 `(planId, submitter, signalId, idempotencyKey)`），不再由载荷哈希派生订单号；跨轨差异在于去重键构成与重放响应（见下一行） |
| `〔范围裁决〕` at-least-once 重试对「出生重放 / 纯文件写重放」的响应 | 静默幂等吸收：同一 `(zhixu_id, sender_id, fact_key)` 出生重试与重复纯文件写均返回原结果（`duplicate=true`） | 统一 `submitSignal`：出生路径重复命中 `(planId, submitter, signalId, idempotencyKey)` 时 revert `DuplicateTriggerKey`（携带 `existingOrderId`）；纯文件写（`signalId == 0`）重复命中 `usedFileWriteKeys` 时 revert `DuplicateFileWriteKey`；普通重复业务信号 first-win 幂等吸收 | 重试方在两轨拿到的响应面不同（云轨返回原单号/成功，链轨出生重放 revert `DuplicateTriggerKey` 且纯文件写重放 revert `DuplicateFileWriteKey`），调用方不能假设错误面同构 |
| `〔范围裁决〕` 请求级鉴权门与发信权 | HTTP 入口（`/v0/signals` 等）挂**全局/部署级 HMAC 验签**（`httpAuth.senders` 密钥表）校验 `sender_id` 与时间戳/nonce，并在信号写入前执行阶段级 `authorizeSignalSender` 强校验（要求 `sender_id` 匹配该阶段当单已指派执行者，且经云侧 `local` supplier registry 校验有效） | 只认目标阶段的 `assigned supplier account`（active patch → 计划 default → dynamic 未指派为 0），经 `UVPIdentityRegistry.accountOf` 实时解析且 SID 必须已注册（2 态永久生效）；`submitSignal` 支持 EIP-712 签名代付（EOA ECDSA / 合约 EIP-1271，`msg.sender` 仅作 relayer；空 signature 时 `msg.sender` 必须等于 submitter） | 两轨均执行阶段级发信者强校验，但认证底座不同：云轨为部署级 HMAC + `authorizeSignalSender`（库内 supplier registry），链轨为阶段绑定钱包 EIP-712/EIP-1271 签名 + `UVPIdentityRegistry` |
| 跨秩序协调（Dock 外围控制器） | 协议内核无 `supplierType: dock` / 无内核态 `dock_link`；`kind: Dock` 外围规格由 `uvp-core analyzeDock` 解析，云轨 `uvp` 内置 Dock 模块以普通执行者身份观测 A 订单并向 B 订单提交签名信号 | 同左：合约内核无 Dock 原语，链轨 `UVPDockSupplier` 消费同一 `uvp.dock.v1` 规格，以普通 assigned supplier account 提交 B 侧信号并照常过 B 侧 `validWhen` 与鉴权门 | 两轨同口径：协议内核保持单一订单语义，`kind: Dock` 统一作为双轨共享的外围控制器规格执行 |
| `〔实现不对称〕` Dock 动态目标阶段声明 `receiveSignals`（`DK013`） | 编译期拒绝（`DockTarget::Cloud` 触发 `DK013`：云轨内置 Dock 模块是信号桥接器、不承载可执行投递端点，无静态 `executor.supplierID` 的动态目标阶段不得声明 `receiveSignals`） | 编译期接受（`DockTarget::Chain` 不触发 `DK013`：链轨 `UVPDockSupplier` 作为普通 assigned supplier account 参与目标阶段，目标动态阶段允许声明 `receiveSignals`，也允许零 `receiveSignals`） | 两轨现均允许动态 Dock 目标阶段零 `receiveSignals`，同一份零 `receiveSignals` 的动态目标阶段定义在云链两轨可直接同源编译；仅当动态目标阶段额外声明 `receiveSignals` 时，云轨触发 `DK013` 拒绝而链轨接受 |
| 零 `receiveSignals` 且零出生信号的阶段（仅 `sendSignals`） | 接受（该阶段无 hook，发射权由执行者身份与 `validWhen` 把关） | 接受（两轨完全同构：`receiveSignals` 纯粹表达下游拉取守卫，非出生阶段不强制声明 `receiveSignals`，发射权由执行者身份与 `validWhen` 把关） | 两轨同接受，无跨轨差异 |
| 既有订单非出生阶段的「阶段激活发信门」 | 不设运行期阶段激活门：既有订单上任意阶段在成员校验、执行者身份校验与 `validWhen` 通过后即可直接提交信号 | 不设运行期阶段激活门：既有订单上任意阶段统一由执行者身份（assigned supplier account）与 `validWhen` 把关，不要求按需激活证明 | 两轨同口径：均不设运行期阶段激活门 |
| 出生集非空阶段的成员与执行者校验 | 拒绝非法形状（共享 `uvp-core analyze` 校验） | 拒绝非法形状（同一共享 `uvp-core analyze` 校验） | 两轨同拒（单源共享校验，非轨差异） |
| 多出生信号 | 接受（多条出生信号合法） | 接受（多条 trigger hook 合法） | 两轨同口径：读面必须显式枚举/选择出生线 |
| `〔实现不对称〕` 同阶段 `trigger` 信号名与 `receiveSignals` 通道名同名冲突 | 分开存储并接受 | 编译期 lowering 均落入 `<stage>#<signalName>` 命名空间，同名冲突在编译期拒绝 | 跨轨可移植的定义不得在同一阶段内让 `trigger: true` 信号名与 `receiveSignals` 通道名重名 |
| `〔范围裁决〕` dynamic 阶段（无 `executor` 块、仅被 `selectedStages` 覆盖且声明 `receiveSignals`） | 接受（云 runtime 按云侧执行者解析承接） | 接受（须被静态执行者 `selectedStages` 可达；`supplierBindingsRoot` 中为 dynamic 模式、无默认 supplier；运行期由 selector 在首信号前指派 `supplierId`，未指派 revert `StageSupplierNotAssigned`） | 两轨都接受该定义形态；运行期指派机制不同（云侧动态配置 vs 链上强注册 + 首信号前指派门） |
| 静态 `executor`（`fixed`）阶段的 StagePatch 与清空重置 | 纯 `fixed`/`dynamic` 两态模型（无 `candidate` 模式）：带静态 `executor` 的阶段锁定为 `fixed`，禁止运行期 StagePatch，亦不支持 `{}` 重置回退至静态默认或清空 dynamic 阶段指派 | 纯 `fixed`/`dynamic` 两态模型（无 `candidate` 模式）：带静态 `executor` 的阶段一律视为 `fixed`，禁止 StagePatch（revert `StageSupplierPatchForbiddenOnFixedStage`），亦不支持 `{}` 重置回退或清空指派归零 | 两轨同口径：均执行纯 `fixed`/`dynamic` 两态模型，禁止对静态阶段改派、重置回退或清空指派 |
| `〔范围裁决〕` StagePatch 交接（Handoff）与防重放 nonce | selector 提供 `previous_supplier_id` 即可完成改派，不要求原执行者联签，也无 per-stage nonce | 改派必须携带原执行者 EIP-712/EIP-1271 联签（`Handoff`）及严格递增的 `patchNonce`；且一旦该阶段被显式 patch 过，即使 `signalCount == 0` 后续变更也必须走 `Handoff`（单方 `Assign` revert `StageAlreadyAssigned`） | 两轨改派信任模型不同：云轨由 selector 单方提交旧值，链轨强制双签交接与严格递增 nonce，且首次显式指派后即锁死单方 `Assign` |
| 同一 signalKey 被多个阶段/hook 观察 | 接受（依赖索引多对多，无阶段 owner） | 接受（单合约 Pull 模型无链上依赖索引与 `HookReady` 推送；各阶段/hook 按需经 `evaluateHook` 独立求值） | 两轨同口径：多观察完全合法 |
| `〔gas/DoS 边界〕` 单 Hook 与单 Dock 输出求值上限 | Hook 不设指令数上限；`DockTarget::Cloud` 单 Dock 输出上限为指令数 ≤ 256、Delay 节点 ≤ 16；无锚衰减窗口 `Ready` 态读面 `srcDueAt` 返回 `nil` | 链上单合约 Pull 模型仅存 `hooksRoot`，无整计划依赖键上限或单键扇出限制；单条 Hook 受 `UVPHookEvaluator` 求值上限约束（指令数 ≤ 96、唯一信号 ≤ 64、Delay 节点 ≤ 8）；`DockTarget::Chain` 单 Dock 输出上限为指令数 ≤ 96（`DK017`）、Delay 节点 ≤ 16；无锚衰减窗口 `Ready` 态读面 `UVPDockEvaluator` 返回 `dueAt = expiresAt`（锁存有锚 `Ready` 均清零为 `0`） | 规模上限是链上防 DoS 成本边界，不改变语言语义；97~256 指令的 Dock 输出不可直接移植上链；消费无锚衰减窗口读面时须区分两轨 `srcDueAt`/`dueAt` 呈现 |
| `〔范围裁决〕` `spec.nucleation` 与 `spec.platform.type = "cbdc"` | **架构级有意保留，禁止撤销**：保留 `spec.nucleation` 字段与 `cbdc` 轨道枚举占位，不进入逻辑指纹 | **架构级有意保留，禁止撤销**：保留 `spec.nucleation` 字段解析与 `cbdc` 轨道类型占位，不进入逻辑指纹 | 属于体系级治理/未来轨道预留锚点，各轨解析器、文档与测试均须保留，严禁以「未消费」为由删除 |
| `spec.stages[].fileWriteTargets`（跨阶段文件写授权） | 接受：`<stage>` 通配或 `<stage>.<fileKey>` 精确 allowlist（self 隐式，禁通配与精确重叠）；writer 阶段当前 assigned supplier 即写权主体，复用阶段 supplier 授权 | 接受：同一 allowlist 语义（writer→target 方向）；写权由 writer 阶段 `assigned supplier account` 承接 | 两轨同义；`fileWriteTargets` 只做定义级引用校验，运行期授权复用阶段 supplier 授权 |
| `〔范围裁决〕` `fileResources` 的声明与产物边界 | 键名非空且无首尾空白，条目值为不透明非空合法 JSON（不要求对象形态或 `fileType`），原样保存，非空时纳入逻辑指纹（遵循无浮点 Canonical JSON） | 定义级校验与逻辑指纹同左；但 dynamic 阶段（无静态 `supplierID`）不把静态 `fileResources` 编入 `OnchainHookPlanArtifact`（见链轨 `known-issues.md` `C-04`） | 定义级校验与逻辑指纹两轨一致，但链轨 dynamic 阶段产物不携带静态 `fileResources` 表 |
| 文件写入模式（运行期） | bare signal、bare file、atomic signal+file、`fileWriteTargets` 跨阶段写四模式；file-only 不计业务信号、不跑 admission/hook | 同左四模式；signal 与 file 同笔原子生效，跨阶段写受 `fileWriteTargets` allowlist 约束 | 模式与授权语义同构；存储/事件/API 形态属实现层 |
| `〔实现不对称〕` Dock `bindLink` 校验与 `fileWriteTargets` 跨阶段写语义 | Dock `bindLink` 允许 `toConsentStageID == toStage`、不校验目标阶段归属、同 `link_id` 幂等吸收；文件写入权限取发信方所属各阶段的并集，不支持跨阶段原子 `signal+files` | Dock `bindLink` 强制校验 `selectorBinding`、控制器归属，并在重复绑定时 revert；`submitSignal` 支持单笔内绑定单一 `writerStageId` 向多个目标阶段做原子 `signal+files` 写入 | 两轨在 Dock 绑定门禁严苛度与跨阶段文件写原子性上存在实现不对称，跨轨编排与测试不得假设同构 |
| 文件资源存储与完整性 | 运行期按 opaque `{key, payload}` 保存；不在共享层定义文件操作状态机、rolling/双哈希 | 同左；只保存 runtime 自有的 `{key, payload}`，同 key 覆盖，无 handle/版本号 | 跨轨不互认文件哈希；正文版本与完整性归应用/轨道，不得假设可读正文 |
| 批量信号提交 | HTTP `/v0/signals` **不提供批量提交**，仅支持单条提交 | 同样不提供 Batch：`submitSignal` 每次只接收一个 `SignalSubmission`；EVM 调用方自行串联多次单信号调用时，每一步仍按单信号独立裁决与回滚 | 两轨同口径：每条外部信号都是独立原子事件，不存在整批 revert 的批量入口 |
| 嵌套延时形态的裁决 | 编译期拒绝（`uvp-core` 解析层 `reject_nested_delay`） | 编译期拒绝（同左；链上 `UVPHookEvaluator` 不重复运行 `UVPInstructionValidator`，绕过编译器手工构造的 plan 属 §2「手工 plan 作者自负」） | 两轨同拒：嵌套延时由双轨共享编译期拒绝，无跨轨差异 |
| `〔实现不对称〕` YAML 裸标量装载 | Go 装载：`Y`/`yes`/`on`→布尔、`010`→8、`1_000`→1000 | TS 装载：`010`→10、其余按字符串 | 同一未加引号的 YAML 跨轨可能派生出不同逻辑指纹（Rust 正本按 `"010"` 字符串）；所有标量值位一律加引号是作者纪律 |
| `〔链物理〕` 成熟裁决边界 | 无毫秒宽限窗：在数据库时钟域严格按全序于精确 `due` 边界采用半开区间 `[t_a, t_a + d)` 裁决——严格 `< due` 到达的负事实参与裁决判负赢（`cxl`），精确 `t == due` 边界延时先于同刻到达信号成熟判正赢（`Ready`，未锁存则继续在 `due` 纳入同刻事实；在线求值与回放同口径） | `block.timestamp` 秒域、无毫秒宽限；核心 `UVPHookEvaluator` 与外围 `UVPDockEvaluator`（经 `getSignal` 读取 `signalSeq`）按 `(timestamp, seq)` 块内全序裁决，因延时成熟键 `delayKey = (due, 0) < (due, signalSeq >= 1)`，精确 `t == due` 边界同判正赢（`Ready`） | 两轨统一采用半开区间 `[t_a, t_a + d)`（严格 `< due` 负赢、`== due` 正赢，在线求值、回放与链上合约三线一致），无极性分歧；仅保留时钟域精度差异（云轨数据库时钟域 vs 链轨 `block.timestamp` 秒域） |
| `〔链物理〕` 求值超时熔断（`poison` 终态） | 有：FFI 连续求值超时或永久求值失败熔断为 `poison`，人工 revive 是唯一出口 | 无：链上交易无求值超时熔断概念 | 跨轨对账时须剔除云轨 `poison` 态订单/钩子 |

---

## 2. 补充纪律

- **跨阶段文件写授权实现落点**：本阶段自身隐式可写；跨阶段写只按 writer 阶段的 `fileWriteTargets` 判定，写权随该 writer 阶段在本订单的当前 assigned supplier 变化（链轨在 `submitSignal` 跨阶段写文件时按需校验基于 `capabilitiesRoot` 的 `fileWriterProof`，云轨由运行期直接按阶段声明校验）。
- **手工 plan 作者自负（两轨通用纪律）**：编译器是唯一正规入口。绕过编译器手工构造的 plan 不受编译期语义门保护，缺陷会在运行期才暴露（例如链轨手工构造「复合出生钩子」在出生时先被判 Cancelled，导致 `InvalidTriggerHook` 整笔回滚）。手工构造 plan 或 artifact 的一切后果由作者自负。

---

## 3. 待办事项

以下跨仓与对齐事项已登记为后续任务，不在本轮修改：

1. **`fileWriteTargets` 约束登记**：定义级引用校验（闭集、不自指、去重）已由 uvp-core 实现；是否登记进 `protocol/uvp-constraints.v1.json` 由后续协议批次处理，运行期授权不得再引入独立 capability。
