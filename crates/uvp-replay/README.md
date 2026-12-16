# uvp-replay

重放 oracle 家族，两条轨道各持一个入口：

- **链轨**（`replay_json` / `replay_chain_events`）：原生 Pull 链上事件流回放
  oracle——给定按 `(blockNumber, logIndex)` 排序的合约事件
  （`PlanCommitted` / `OrderRegistered` / `OrderTriggered` / `SignalSubmitted`），
  完成信号 first-writer-wins 落账、准入校验（`admission-rejected`）与出生一致
  性校验（`order-trigger-mismatch`），随后在 `eval_now`（显式 `options.now`
  或订单最大 `submittedAt`）通过单源 `uvp_hook_dsl::rpn::evaluate_hook` 对
  `plan.compiledHooks` 做无状态四态求值，产出 `{ state, mismatches }`。
- **云轨**（`cloud/`，`replay_compiled_hook_json`）：云侧事实日志重放
  走带——把 DB 持久化的依赖信号事实按受理因果序逐条喂给纯函数
  kernel（uvp-hook-dsl cloud AST 求值器），在每个事实截点与 wait 成熟
  决策点求值并施加终态吸收，复现在线裁决的时间线（先到先成立：负依赖
  晚到不翻转已就绪的裁决），产出 hook_state 词表口径的期望状态
  （`ready`/`wait`/`cxl`/`init`），供对账方与库内状态逐行 diff。请求
  形态：`{"ast": <uvp.cloudAst.v1>, "facts": [{"signalName", "arrivedAt"}]
  （按受理序，走带不重排）, "now": "<RFC3339>"}`；订阅模式入口短路为
  `ready`（首事件即是就绪事件，事实不参与裁决）。

两轨输入域与输出域互不重叠，不共享状态模型；共享的是“确定性重放裁决持久化
状态”的 oracle 职责与 hook 状态词表。

## 状态词表

hook 运行态状态名与云侧 hook_state 语义层、合约 `HookStatus` 枚举统一：

| oracle 序列化值 | 合约枚举 | 含义 |
|---|---|---|
| `init` | `Init` | 尚无足够事实到达 |
| `wait` | `Wait` | 等待延时到期（携带 `dueAt`） |
| `ready` | `Ready` | 条件已满足 |
| `cxl` | `Cancelled` | 负向条件成立，终态 |

## 链轨事件与校验契约

- 仅接受 4 类原生 Pull 链事件：`PlanCommitted`、`OrderRegistered`、
  `OrderTriggered`、`SignalSubmitted`（支持可选 `signalSeq` 决定同秒因果序）；
  其它事件名一律按 `unsupported chain-mode value` 失败。
- `PlanCommitted.plan`：`compiledHooks` 必填，`dependencyIndex` 与 `admissions`
  可选；若携带 `dependencyIndex` 则仍校验其与指令 `SIGNAL` 键的双向镜像。
- `SignalSubmitted`：同 `signalKey` 严格 first-writer-wins；若命中 `admissions`
  且在 `submittedAt` 求值未达 `Ready`，记入 `admission-rejected` 且不落账。
- `OrderTriggered`：记录订单出生事务与触发元数据，同一订单冲突重放直接报错，
  并与首条 `SignalSubmitted` 交叉核验 `order-trigger-mismatch`。
- `options.now`：支持 Unix 秒整数或 RFC3339 字符串；缺省取该订单已落账信号的
  最大 `submittedAt`。

## 指令集

冻结指令集 `SIGNAL` / `NOT` / `AND` / `OR` / `DELAY`：撮合扇入指令不在
指令集内，合约枚举与编码门同步收口。
`AND` / `OR` 的编码门要求 arity ≥ 2（k=1 观察入口是 cloud 运行时投递
形态，链上无对应物，编码层即拒绝）。携带指令集之外指令的 plan 在注册门即按
`unsupported chain-mode instruction` 失败。
