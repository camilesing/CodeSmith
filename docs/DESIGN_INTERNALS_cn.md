# 架构 —— 可插拔框架核心

本文档描述 **provider 可插拔** 层：CodeSmith 技术栈如何将 LLM 的*抽象*与
*实现*分离，以及宿主如何在构建时像搭 Lego 积木一样组装 provider。

更平缓的全代码库概览见 [ARCHITECTURE.md](ARCHITECTURE.md)。
规划中的工作见 [`ROADMAP.md`](../ROADMAP.md)。

## 设计目标

1. **框架核心，LangChain 风格** —— 一小组 trait（`LlmClient`、
   `ProviderFactory`）加上一个任何 provider 都能插入的注册表，核心中
   不编译任何具体客户端。
2. **抽象 / 实现分离，pi-mono 风格** —— 宿主从不指名具体客户端类型；
   它构建一个中立的 `ProviderConfig`，向 `ProviderRegistry` 请求客户端。
   开发者可以通过注册另一个工厂来替换任何实现。
3. **安装时的 Lego 积木** —— provider 住在独立的 `codesmith-providers`
   crate 中、位于 Cargo feature 之后；宿主只引入自己需要的部分。

## Crate 分层

```
                         ┌───────────────────────────┐
                         │ codesmith-config           │  ProviderKind, config TOML
                         │ codesmith-secrets          │  key resolution
                         └─────────────┬─────────────┘
                                       │ dep
              ┌────────────────────────┴────────────────────────┐
              ▼                                                  ▼
┌──────────────────────────────┐                ┌─────────────────────────────┐
│ codesmith-agent (CORE)       │                │ codesmith-providers (IMPLS) │
│  • llm_client::LlmClient     │   traits ─────▶│  • mock (echo, no network)   │
│  • provider::{ProviderId,    │   ◀──── cfg    │  • rig factories: openai /   │
│      ProviderConfig,         │     features   │    anthropic / deepseek /    │
│      ProviderFactory,        │                │    openai-compat ×13         │
│      ProviderRegistry}       │                │    (catalog: providers.toml) │
│  • models, retry             │                └─────────────────────────────┘
└──────────────┬───────────────┘                            ▲
               │ path dep                                    │ path dep
               ▼                                             │
┌──────────────────────────────┐                            │
│ codesmith-agent-runtime      │                            │
│  • Engine, prompt_runtime,   │                            │
│    retry_status, config_types│                            │
└──────────────┬───────────────┘                            │
               │ path dep                                    │
               ▼                                             │
┌──────────────────────────────────────────────────────────┐ │
│ codesmith-cli  (HOST / binary: `codesmith`)               │─┘ (optional)
│  • build_engine → resolve_llm_client → registry.build     │
│  • Config, logging, retry_status (UI globals)             │
└───────────────────────────────────────────────────────────┘
```

真正要紧的箭头：**`codesmith-cli` 依赖 `codesmith-providers`
（可选、feature 门控），绝不反向依赖。** Provider 只依赖
`codesmith-agent` 与 `codesmith-config`（声明式 `providers.toml` 的
schema 与加载器）。

## provider 接缝

客户端的构建不需要宿主指名任何具体类型：

```text
  Host (cli REPL)                 codesmith-agent                  codesmith-providers
  ─────────                       ──────────────                   ───────────────────
  Config ──▶ resolve_llm_client
                 │ builds ProviderConfig
                 │ (provider + 5 neutral fields)
                 ▼
               ProviderRegistry::build(&cfg)
                 │ resolves factory by cfg.provider
                 ▼
               ProviderFactory::build(&cfg) ───────▶ MockClient / RigLlmClient / ...
                 │
                 ▼
               LlmClientHandle (Arc<dyn LlmClient>)
```

- **`ProviderId`** —— 开放联合类型：已知 provider 用 `Builtin(ProviderKind)`，
  其余任何东西用 `Custom(String)`。镜像 pi-ai 的 `KnownProvider | string`。
- **`ProviderConfig`** —— 中立的构造输入（`provider`、`api_key`、`base_url`、
  `default_model`、`retry`、`http_headers`）。不依赖宿主的
  `Config`，因此 provider crate 保持宿主无关。
- **`ProviderFactory`** —— `id()` + `build(&cfg) -> LlmClientHandle`。在
  `codesmith-providers`（或你自己的 crate）中实现并注册它。
- **`ProviderRegistry`** —— `HashMap<ProviderId, Arc<dyn ProviderFactory>>`。
  `register` 执行 upsert（后写胜出，类似 pi-ai 的 `setProvider`）；`build`
  解析并委托，若无匹配则以已注册的 id 集合报错。

## 框架核心 agent 接缝

上文的 provider 接缝是第一个 LangChain 类比。核心还携带一个更完整的
agent 框架，用四个宿主无关的 trait 分别镜像 LangChain 的 `BaseTool` /
`Memory` / `Callbacks` / `AgentExecutor`。它们位于 `codesmith-agent`，
因此任何 provider 或宿主都能驱动 agent 循环，而不依赖
`codesmith-agent-runtime` 的生产 `Engine`。

```text
  Host                             codesmith-agent (CORE)
  ────                             ──────────────────────
  Arc<dyn AgentExecutor> ◀── built from LlmClientHandle + Arc<ToolSet> + Arc<dyn Callback>
        │
        ▼  AgentExecutor::run(&mut dyn ChatHistory, user_text)
   ┌────┴────────────────────────────────────────────────────┐
   │ DefaultAgentExecutor loop (cap = config.max_steps):      │
   │   build MessageRequest from ChatHistory + ToolSet        │
   │   ▶ Callback::on_llm_start  → LlmClient::create_message  │
   │                                _stream                   │
   │   ▶ accumulate StreamEvent → Vec<ContentBlock>           │
   │   ▶ Callback::on_llm_end    → push assistant Message     │
   │   extract ContentBlock::ToolUse{ id, name, input }       │
   │   if none → Callback::on_complete(NoToolCalls); return   │
   │   for each tool_use:                                     │
   │     ▶ Callback::on_tool_start → Tool::run(input)         │
   │     ▶ Callback::on_tool_end   → push ToolResult Message  │
   │   ▶ Callback::on_step; if step+1 >= max_steps → return  │
   └──────────────────────────────────────────────────────────┘
```

- **`Tool`**（`tools::Tool`）—— 可执行工具契约（LangChain `BaseTool`
  的类比）。宿主无关：每个实现自带自己的依赖，`tools::Tool::run`
  只接收一个已解析的 `input` —— 核心中**没有每次调用的胖
  `ToolContext`**（那个位于 `codesmith-agent-runtime::tools::spec`）。
  桥接到生产 `ToolSpec`+`ToolContext` 的是 `ToolSpecAdapter`（位于
  `codesmith-agent-runtime::tools::framework_adapter`）：它捕获一个
  共享的 `ToolContext`，并把 `run` 委托给 `ToolSpec::execute`。发送给
  模型的 wire 定义是独立的 `models::Tool`；`ToolSet` 通过 `to_api_tools()`
  将可执行形式转换为 wire 形式。
- **`ChatHistory`**（`memory::ChatHistory`）—— 转录视图（LangChain
  `Memory` 的类比）：`messages` / `push` / `clear`。`VecChatHistory` 是
  内存中的默认实现；宿主通过 `SessionChatHistory`（位于
  `codesmith-agent-runtime::session_history`）以自己的 `Session`
  为其支撑。
- **`Callback`**（`callback::Callback`）—— 观察钩子（LangChain
  `Callbacks` 的类比）：`on_llm_start` / `on_llm_end` / `on_tool_start` /
  `on_tool_end` / `on_step` / `on_complete`，全部默认为空操作。
  `CallbackSet` 扇出到多个观察者；`NoopCallback` 是默认值。桥接到宿主
  `Event` UI 通道 + `HookHost` shell 钩子的是 `CallbackBridge`（位于
  `codesmith-agent-runtime::callback_bridge`）：它把工具生命周期
  钩子转发到两条路径上，`on_llm_start` 会清空桥的块公告去重集；
  LLM-end/step/complete 钩子是已文档化的空操作
  （那些归生产调用方与流归约代码所有）。
- **`AgentExecutor`**（`executor::AgentExecutor`）—— 驱动循环；
  `DefaultAgentExecutor` 是参考实现（核心内）。宿主侧的
  `HostAgentExecutor`（位于
  `codesmith-agent-runtime::engine::host_executor`）镜像了跑在三个桥
  之上的裸循环，并承载生产护栏 —— 共 **十项**（完整清单见
  `host_executor.rs` 模块文档的 "Absorbed guardrails"）：

  - **loop-guard** —— 拦截第 3 次相同调用，3/8 次连续失败时警告/中止；
    per-tool / post-tool 接缝。
  - **LSP flush** —— 每次成功的 edit 后收集诊断，在下一次请求前作为一条
    user 消息冲刷出去；per-tool / per-step 请求前接缝。
  - **transparent-retry** —— 流在中途死亡且尚无任何内容提交时重发请求，
    最多 3 次，一轮健康后重置预算；per-step post-stream 接缝。
  - **steer** —— 在下一次请求前把排队的用户输入排空为 `user` 消息；
    per-step 请求前接缝。
  - **approval** —— 把写/代码执行工具挡在用户许可之后：按 wire 工具 id
    发出 `ApprovalRequired` 并阻塞在决策通道上；被拒绝 ⇒
    `permission_denied` 错误、工具跳过；per-tool 接缝。静态推导来自
    `Tool::capabilities`；逐输入覆盖与沙箱提权推迟（见
    `host_executor.rs` 模块文档）。
  - **compaction** —— 不经过 LLM 调用即对超过 32KB 缓存触发线的陈旧工具
    结果做 micro-compact，随后在 `should_compact` 通过时经由 LLM 摘要自动
    压缩；两者都通过 `clear()`+`push()` 整体替换；摘要路径合并摘要提示词、
    重注入附件并做压缩后清理；per-step 请求前接缝。增强与工作集钉扎推迟
    （见 `host_executor.rs` 模块文档）。
  - 另有 **capacity**、**subagent**（完成挂起 + 哨兵）、
    **early-tool-start**，以及 **cycle** 护栏。

per-step 机制按阶段拆分为 `engine/turn/` 下的私有子模块（`stream.rs`、
`batches.rs`、`approval.rs`、`seams.rs`、`postprocess.rs`、
`truncation.rs`）；`host_executor.rs` 保留 step 循环本身以及它直接拥有的
横切护栏。

**内部可变性切片。** LSP 累加器、steer 接收器、approval 接收器与压缩探针
是内部可变性（interior-mutability）切片：`AgentExecutor::run` 是 `&self`，
而累加器在 collect/flush 时变更、`try_recv`/`recv` 取 `&mut self`。
`LspProbe.pending` 是 `Arc<std::sync::Mutex<Vec<DiagnosticBlock>>>`（锁绝不
跨 `await` 持有，与 `CallbackBridge` 一致）。

`steer` 是 `Option<Arc<tokio::sync::Mutex<mpsc::Receiver<String>>>>` —— 用
`tokio::sync::Mutex`（而非 `std`）是为了让守卫可以跨越子代理阻塞挂起的
`biased select!` steer 臂里阻塞的 `recv().await`（与 `approval` 同理；请
求前的 `try_recv` 排空是非阻塞且无竞争的 —— 单消费者 —— 因此 tokio
mutex 在那里是一次零成本升级）。

这些切片跨 `run` 调用持久存在：某个以 `MaxSteps` 结束的 turn 里一次
edit 的诊断会在下一个 turn 的首次 flush 时浮现，turn 之间排队的 steer
会在下一个 turn 的首次排空时被拾取。`approval` 使用
`Option<Arc<tokio::sync::Mutex<mpsc::Receiver<ApprovalDecision>>>>`，因为
守卫必须跨越阻塞的 `recv().await`（std mutex 守卫不是 `Send`）。

**压缩状态。** `compaction` 携带
`micro_state: Arc<std::sync::Mutex<MicroCompactState>>` 和
`circuit_breaker: Arc<std::sync::Mutex<CompactionCircuitBreaker>>`（没有锁
跨越 `await` —— 消息在异步 `compact_messages_safe` 调用之前被克隆出
去），跨 `run` 调用持久存在，因此 turn N 上一次失败的压缩在 turn N+1 上
仍会触发熔断器（与 `Session.micro_compact_state` /
`Session.circuit_breaker` 一致）。

**会话事实账本。** 压缩与容量探针还携带会话事实账本（`Session::fact_ledger`，
`compaction/fact_ledger.rs`）：每次压缩的丢弃集都会喂给它经规则抽取的绝
不可丢失事实（任务约束、关键路径、失败原因），它渲染出的小节搭乘每一次
压缩摘要与 cycle 重置种子，而第一条任务指令在低于
`TASK_INSTRUCTION_PIN_TOKEN_CAP` 时由 `plan_compaction` 逐字钉住。

该账本也是反思循环的存储：分层摘要的 "Refuted Assumptions &
Invariants"（被推翻的假设与不变量）小节 —— 模型从自身失败中得出的教训
—— 会被解析回账本、成为 `RefutedAssumption` 条目，因此一条学到的
不变量比携带它的摘要活得更久（不涉及任何外部 playbook 知识）。

**交付物看门狗。** 一个独立的交付物看门狗（`engine/deliverables.rs`，
执行器上的 `DeliverablesProbe`）共享请求前接缝：从任务指令解析出的输出
路径每 `DELIVERABLES_CHECK_CADENCE_STEPS` 步在磁盘上复查一次，缺失的路径
作为一条 `<codesmith:runtime_event kind="deliverables_check">` user 消息
推回，使缺失的交付物在运行中途浮现，而不是等到评分时。

压缩摘要还要通过一道分层小节门控（`summary_section_count`）：一次平坦抽
取会重试一次。transparent-retry 复用局部状态模式（每次运行的 `u32` 计数
器，与 loop-guard 一致）。护栏状态经宿主的 `Event` 通道（`event_tx`）浮
出，而非经 `Callback`。`StopReason`（`NoToolCalls` / `MaxSteps` /
`Error`）是终止结果。

**LSP flush 的已知缺口（设计如此）：** `apply_patch` 路径推导被推迟（需要
`HostServices::preflight_apply_patch_paths`，没有重量级宿主 trait 就无法从
`agent-runtime` 触达）；合成冲刷消息不携带 `<turn_meta>` 增强（框架路径目
前任何地方都没有 turn_meta —— 横切的宿主侧关注点，已推迟）；推送没有
`emit_session_updated`（与执行器其他消息推送一致；UI 呈现已推迟）。

**transparent-retry 的已知取舍（设计如此）：** 生产内联流归约器
（`HostAgentExecutor::reduce_stream`）在流于可发送内容（正文或工具调用）
到达之后死亡时会交付部分内容（`Partial`），只产出 reasoning 时以流错误结束
回合，仅在毫无提交时（`Empty`）重试；反复重发自身尾部的 reasoning（最后
256 字节在 64 KiB 内复现 8 次以上）会在烧光输出预算之前沿同一错误路径中止
——正文输出刻意不纳入，因为代码和表格天然会重复；CORE 参考执行器的
`accumulate_stream`（位于 `codesmith-agent`）仍会在第一个出错的流条目处
放弃并丢弃部分块 —— 这是框架嵌入方的缺口，而非生产缺口。

流前连接错误（`create_message_stream` 的 `Err`）不重试（它们属于上下文
恢复 / 硬失败，一个独立的护栏）；cancel-token 短路
（`should_transparently_retry_stream` 检查 `!cancelled`）已接线（见
`host_executor.rs` 模块文档）；有界预算（`MAX_TRANSPARENT_STREAM_RETRIES = 3`）不会
永远循环。

流式增量（`MessageDelta`/`ThinkingDelta`）经 `Callback::on_stream_delta`
流动 —— 桥把每个增量实时映射到宿主的 `Event` 通道。

provider 目录是声明式的：`providers.toml` 清单（schema 与加载器位于
`codesmith-config`）驱动带 `OnceLock` 缓存的 `default_registry()`，其
`base_url`/`model` 列在宿主传入空的 `ProviderConfig` 值时作为逐 provider
回退 —— 该清单是一个完整的逐 provider 默认来源。

已知限制：解析器链仍回退到硬编码的 `DEFAULT_*` 常量而非清单（env 覆盖），
flash/kimi-code 模型变体留在宿主侧（无清单条目）。两者都记录在
[`ROADMAP.md`](../ROADMAP.md)。

框架 trait 用一个内联 mock LLM + mock 工具验证（见
`crates/agent/src/executor/mod.rs` 测试）—— 不需要 `codesmith-providers`
依赖，与 provider foundation slice 的 `mock` 样例呼应。`ToolSpec` 适配器
还通过在框架执行器上端到端驱动一个真实 `ToolSpec` 得到额外验证（见
`crates/agent-runtime/src/tools/framework_adapter.rs` 测试）。

`CallbackBridge` 则通过在执行器上驱动一次工具调用往返、同时点亮 mock
`Event` 通道与 mock `HookHost` 得到验证（见
`crates/agent-runtime/src/callback_bridge.rs` 测试）。

`host_executor.rs` 模块文档承载全部九个领域完整的 "Known gaps
(by design)"（已知缺口，设计如此）—— LSP flush、系统提示刷新、
thinking-only、transparent-retry、approval、compaction、capacity、
early-tool-start 与 subagent。本叙述详述了其中四个最承重的（LSP flush /
transparent-retry / approval / compaction）；其余五个（系统提示刷新 /
thinking-only / capacity / early-tool-start / subagent）请直接查看模块文
档。

## 扩展系统

扩展系统构建在框架核心 trait 之上。同样的三层拆分适用：

- **契约**（`codesmith-agent::extension`）：扩展作者实现的宿主无关
  trait —— `Extension`（工厂）、`ExtensionApi`（命令式注册面）、
  `ExtensionContext` / `ExtensionCommandContext`（只读为主的宿主状态 +
  陈旧上下文守卫）、`ExtensionEvent`（`#[non_exhaustive]` 最小 6 变体
  集）、`Handler`（观察者）、`ToolDefinition` / `CommandDefinition`
  （贡献契约）。扩展 trait 使用 `#[async_trait]`（不同于框架核心手工的
  `Pin<Box<dyn Future>>`），因为它们面向外部 crate 中的扩展作者，在那里
  这个宏友好得多。
- **运行时**（`codesmith-extensions`）：`ExtensionRunner`（尽力而为的
  事件扇出、`Arc<AtomicU64>` 陈旧上下文守卫、两阶段
  stub→real `ExtensionApi`）、基于 `inventory` 的静态发现
  （`discover_static`）、install-source trait（实现已在规划中；原
  `EventBus` 骨架已在零消费者时删除）。
- **适配器**（`codesmith-agent-runtime`）：`ExtensionToolSpecAdapter` 把
  一个 `Box<dyn ToolDefinition>` 包装成 `ToolSpec`，让 agent 循环看到的
  是一个普通工具（镜像 `ToolSpecAdapter`）；`HostAgentExecutor` 持有
  `Option<Arc<ExtensionRunner>>` 并在四个 turn 接缝上发射事件（TurnStart
  / ToolCall ×2 / ToolResult ×2 / TurnEnd ×2）。
- **宿主接线**（`codesmith-cli`）：`build_extension_runtime()` 在引擎
  构建时运行一次 discover → reconcile → load → `bind_core` 序列（共享
  引擎的 `cancel_token`，使处理器能观察到用户按 ESC）；`ExtensionStateStore`
  （镜像 `SkillStateStore`）逐 id 跟踪启用/禁用；REPL 的 `/extension`
  打印一条未接线提示，运行时重载经 `manage_mods` 工具
  （`action="reload"` → `reload_extension_runtime`）进行。

仓库内扩展 `sample_scratchpad` 练习了全部三个贡献点（工具 + 命令 +
处理器）以及完整的 discover → load → configure → bind_core → emit 路径。

```
   extension author ──impls──▶ codesmith_agent::extension (contract)
                                        │ used by
                                        ▼
              codesmith_extensions (runtime: Runner + discovery + Bus)
                                        │ bridged by
                                        ▼
              codesmith_agent_runtime (ExtensionToolSpecAdapter + executor seams)
                                        │ wired by
                                        ▼
              codesmith_cli (build_extension_runtime + StateStore + manage_mods reload)
```

契约与运行时核心携带完整的 31 变体 `ExtensionEvent` 集合 +
`ExtensionEventKind`/`kind()`、`HandlerOutcome`
（`Continue`/`Cancel`/`Block`/`Transform`）跨处理器链（`Handler::handle`
返回 `Result<HandlerOutcome, _>`）、逐变体的 `ExtensionApi::on_variant`
订阅，以及 `ExtensionRunner::emit` 中的 `catch_unwind` 隔离（所有权进 /
`EmitOutcome` 出）。

在宿主接缝处，`EmitOutcome` 带 `#[must_use]`（强制检查接缝返回值）；
在 `ToolCall` 处遵守 `Block`（跳过分发 → permission-denied）；在
`SessionBefore*` 处遵守 `Cancel`（跳过压缩/切换）；在 `TurnStopping`
处遵守 `Cancel`（倒置的 serial 读法——提示使轮继续，loop guard 限每轮
steer 至多 3 次）；在 `ToolCall` 处还遵守 `Ask`（无视分类把调用路由到
审批决策通道，fail-closed：无通道 ⇒ 拒绝）；在
`Input`/`BeforeAgentStart`/`BeforeProviderRequest`/`ToolResult` 处遵守
`Transform`（改写可操作字段；`ToolResult` 把 emit→`on_tool_end`→传播到
`outcomes[idx]` 的顺序重新安排）；错位的结果映射为 `Continue`。在结果
链之外，`AroundToolHandler`（`ExtensionApi::register_around_tool`）在
`turn::batches` 两条工具分发臂的终端之外组合 通用 Agent 式 `next()` 包裹链
（并行的"复用早启/新跑"——其审批问题在一个独立的串行预派发环节里询问
——与串行的"审批/执行"）—— 从不 `await next` 的
handler 即否决。全部 31 种事件
都从生产接缝发射（`ToolExecutionUpdate` 由 shell 工具的轮询循环经
`ToolContext::progress` 发出，`SessionBeforeFork` 由每条 spawn 路径发出，
`ProjectTrust` 每回合与每次子代理 spawn 发出，`TurnStopping` 由
host_executor 的无工具调用分支发出，五个 workflow 生命周期事件由
`workflow` 引擎与 RPC 桥发出）。`SessionBeforeSwitch`——曾长期是唯一
未发射的一种——已接线到 `/cd` REPL 命令，那是它唯一的触发点（见
`EXTENSIONS.md` 接缝表）。

热重载经 `ExtensionRunner::clear_handlers` + `reload_extension_runtime`
（clear→invalidate→discover→reconcile→load→bind_core）重新填充共享的
runner `Arc`；由 `manage_mods` 工具的 reload 动作触发，且由于 runner
`Arc` 是共享的，REPL 的 `state.extension_runner` 与 Engine 的字段都会
看到更新。

尚未实现：`registerProvider`、
`registerShortcut`/`registerFlag`/渲染器、install-source 实现与 embed
API。扩展间发布/订阅不在计划内 —— 其 §F3 `EventBus` 骨架已在零消费者时
删除。热加载永久排除；只有 install + reload。

## 当前已接线的内容

| 关注点 | 位置 |
|---|---|
| 核心抽象（`LlmClient`、`ProviderFactory`、`ProviderRegistry`） | `crates/agent/src/{llm_client,provider}/` |
| 引擎循环中的注册表（`resolve_llm_client` 从 `default_registry()` 播种） | `crates/cli/src/core/engine.rs` |
| `codesmith-providers` crate：`mock` provider、rig 适配器 `RigLlmClient<C,S>`、Cargo feature | `crates/providers/` |
| 声明式工厂目录（`openai` / `anthropic` / `deepseek` / `openai-compat` ×13） | `crates/providers/providers.toml` |
| 对等桥：reasoning 启发式 + `shape_messages` / `shape_max_tokens` | `crates/providers/src/rig_adapter/{reasoning,shaper}.rs` |
| 经 config 选择 provider，含 `custom_provider` + `[[providers.custom]]` + `--custom-provider <id>`；裸的 `provider = "<custom-id>"` 形式设计上即拒绝 | `crates/config`、`crates/cli` |
| 框架核心 agent trait（`Tool`、`ChatHistory`、`Callback`、`AgentExecutor`） | `crates/agent/src/{tools,memory,callback,executor}/` |
| 宿主桥（`ToolSpecAdapter`、`CallbackBridge`、`SessionChatHistory`）与带护栏集合的生产 `HostAgentExecutor` | `crates/agent-runtime/src/{tools/framework_adapter,callback_bridge,session_history}.rs`、`crates/agent-runtime/src/engine/host_executor.rs` |
| 扩展系统（契约 + 运行时 + 适配器 + 宿主接线） | `crates/agent/src/extension.rs`、`crates/extensions/`、`crates/agent-runtime/src/tools/extension.rs`、`crates/cli/src/extension_state.rs`、`crates/cli/src/interactive/commands/` |
| 扩展系统文档 | `docs/EXTENSIONS.md` |

## 注册一个 provider（开发者指南）

provider 是一个位于 Cargo feature 之后的 `ProviderFactory` 实现。mock
provider（`crates/providers/src/mock.rs`）是参考样例 —— 照它的形状复制
即可新增一个。

```rust
use std::sync::Arc;
use codesmith_agent::llm_client::LlmClientHandle;
use codesmith_agent::provider::{ProviderConfig, ProviderFactory, ProviderId};

pub struct AcmeFactory;
impl ProviderFactory for AcmeFactory {
    fn id(&self) -> ProviderId { ProviderId::from("acme") }
    fn build(&self, cfg: &ProviderConfig) -> anyhow::Result<LlmClientHandle> {
        // construct your client from cfg.api_key / cfg.base_url / cfg.default_model / ...
        todo!()
    }
}
```

宿主播种注册表，并且可以覆盖任何默认项：

```rust
// default_registry() returns a cached &'static ProviderRegistry (built once
// from providers.toml); clone to mutate.
let mut registry = codesmith_providers::default_registry().clone();
registry.register(Arc::new(AcmeFactory));                   // add/replace
let client = registry.build(&cfg)?;                          // never names a concrete type
```