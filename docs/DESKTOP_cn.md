# CodeSmith 桌面端

CodeSmith 桌面端是一个 Tauri 2 应用：UI 整体 vendor 自一个上游开源客户端
（MIT；上游许可证与来源见 `desktop/ui/vendor/THIRD_PARTY_NOTICES.md`），
经机械重命名去品牌后，由翻译层桥接到 `codesmith serve --http`。
`--preset all` 在本应进入终端 REPL 的位置拉起的就是它
（见 [CLI_cn.md](CLI_cn.md) →「桌面 UI（preset `all`）」）。

## 架构

```
Tauri App (desktop/)
├─ WebView（vendored 客户端 UI，75 包闭包）
│   ├─ 我方 boot：__CODESMITH_BOOT__ 插件图 + 第一方品牌行
│   └─ 我方 connection 载体：一元 rpc.call 走 HTTP；所有流走 vendored
│        WebSocket mux（每客户端一条 socket）
│        POST /api/<endpoint> · ws /api/remote.mux ─► 环回桥 127.0.0.1:1421
└─ Rust src-tauri：客户端 RPC 桥（唯一由我方拥有的协议代码）
    ├─ 客户端 RPC 面：session/* settings/* workspace/* commands/* …
    ├─ 流 mux：每条逻辑流 open/item/end/cancel ↔ item/end/error；
    │   升级握手只放行页面源
    ├─ 事件映射器：runtime SSE envelope → 客户端线事件
    │   （每会话单调 seq、assistant-stream revision 严格 +1、
    │    surfaceOp 合成、数值化 turn/step 序号）
    ├─ $events waterfall：审批 / 用户问题经
    │   POST /v1/approvals/{id} 与 /v1/user-input/{thread}/{input} 回执
    └─ 子进程：`codesmith serve --http`（随机端口 + 一次性 token；
       在 `RunEvent::Exit` 时被杀——强制退出的壳不会上报退出，其后端会残留）
```

- 前端除 boot 装配、传输适配与第一方插件 row（工单板与子代理目录两个
  header action、Presets 设置区、全局概览面板——均渲染 vendored 原语）外
  不写新页面 UI；其余像素来自 vendored 产物。
- 上行：客户端路由 → runtime_api REST（`POST /v1/threads/{id}/queue`、
  `…/steer`、`…/interrupt`、`PATCH /v1/threads/{id}`、`GET /v1/models` …）。
- 下行：后端 SSE 流折叠为客户端线事件与 assistant-stream 帧。
- 未实现的端点按 `gateway/method-unavailable` 语义返回错误态
  （客户端渲染错误态，不假装成功）。

### 会话历史

运行时 API 的线程列表只是「一个会话库 + 运行时线程」的视图。CLI/ACP 对话
保存在 `~/.codesmith/sessions/*.json`；桌面从未打开过的会话直接按文件列出
（id、标题、工作目录、模型、模式、时间戳），打开时每次读取都从会话文件投影
出 turn/item。服务启动时不再导入或复制任何东西。线程 id 就是保存的会话 id，
因此终端里开始的对话会与 UI 创建的对话并列出现在侧栏（未注册为 Workspace
的目录归入「未分组」），`codesmith --resume` 访问的也是同一个对话。

写操作——发消息、重命名、排队、goal 操作、fork——会按需物化线程的运行态记录
（队列、审批、在线引擎），每轮完成的 transcript 会写回同一个会话文件。因此
UI 的轮次对 `codesmith --resume` 可见，CLI 的轮次对 UI 可见；运行时的
turn/item 文件只是在线执行投影，不是第二份对话存储。UI 新建的顶层对话在
第一轮完成时也会得到会话文件。

会话文件始终是对话的权威来源：标题/模型/模式/归档的修改会同步写回它，每次
读取详情都从它投影最新历史。`POST /v1/sessions/{id}/resume-thread` 保留为
显式物化入口，供不想先发一轮消息的客户端使用。已知限制：每个会话单写者——
CLI 与 serve 进程同时恢复同一对话时以最后写入者为准。

## vendor 管线与去品牌

`desktop/scripts/vendor_client.py` 从本地上游 checkout（经 `--upstream` 或
`CODESMITH_DESKTOP_UPSTREAM` 环境变量定位）拷贝已构建的客户端闭包，
依次应用：

1. **VENDOR_PATCHES**——精确字符串的产品补丁：产品文案与小幅行为差异
  （上游字符串消失即 fail-loud）。
2. **REWRITES**——作用于每个 vendored 文本文件的机械改写表（顺序敏感）：
   上游包作用域 → `@codesmith/*`、bundler 标识符、上游全局 →
   `__CODESMITH_*`、上游环境变量名 → `CODESMITH_*`、产品文案，以及小写
   上游前缀（CSS 变量、存储键、URL scheme）→ `cds-`（**长度不变**，
   硬编码偏移如 `key.slice(21)` 保持有效）。改写表（含精确源字符串）
   连同上游 commit 与逐文件哈希记录在 `ui/vendor/VENDOR.json`；
   重复执行是幂等的。

桌面的版本显示（侧栏品牌徽标与设置 → 通用的"当前版本"行）展示 CLI
版本：一对补丁把 vendored 读取（上游把自家构建戳固化进构建产物）改指
`globalThis.__CODESMITH_CLIENT_VERSION__`，由 boot 入口取 workspace
`Cargo.toml` 的版本设置（vite define，每次 serve/build 重新读取，版本
升级无需重新 vendor）。lib 的 find 锚定在固化的字面量上，上游重新构建
后会在 VENDOR_PATCHES 处 fail-loud，需要随之更新。

侧栏徽标再在版本后缀上运行中后端的构建 commit 前 8 位（如
`0.14.0-7a2f60ad`）：后端经 `GET /v1/runtime/info` 报告 `build.rs` 嵌入
的短 SHA，bridge 以 `GET /api/runtime.info` 转发，`transport.ts` 在客户端
挂载前把它发布为 `globalThis.__CODESMITH_CLIENT_COMMIT_HASH__`。它跟随
实际运行的后端——重编并重启 `codesmith` 后即更新，即使 UI bundle 未变
（若用 vite 烘焙哈希，显示的只会是 UI 构建的 commit）。

随后 `desktop/scripts/gen_boot_graph.mjs` 生成 boot 图
（`ui/src/boot-graph.generated.ts`）并把 classic-script bundle（连同其编译产物
`assets/`）暂存到 `ui/public/plugins/`；bundle 引用了未暂存的资源时直接失败。
`desktop/scripts/check_brand.py` 强制"无上游品牌"
规则（出现品牌命中即退出码 1；仅 `THIRD_PARTY_NOTICES.md` 的版权行与
`VENDOR.json` 的来源记录豁免）。每次刷新 vendor 后运行：

```sh
python3 desktop/scripts/vendor_client.py && node desktop/scripts/gen_boot_graph.mjs
python3 desktop/scripts/check_brand.py
```

LICENSE 原样拷贝；MIT 声明与署名保留在 `ui/vendor/THIRD_PARTY_NOTICES.md`。

## 应用图标

`desktop/src-tauri/icons/` 存放品牌徽标：`icon.png`（1024×1024，运行时/dev
使用的源）与 `icon.icns`（打包的 macOS 应用，由该 PNG 经 `icon.iconset` +
`iconutil` 生成）。打包的 `.app` 从 bundle 取图标；dev 运行（`codesmith ui`、
裸 `cargo run`）是未打包的二进制，否则 Dock 只会显示通用可执行图标，因此
`set_dock_icon`（`src-tauri/src/lib.rs`）在启动时经 AppKit 用内嵌 PNG 设置
图标——直接使用 tauri 已带入锁文件的 `objc2` / `objc2-app-kit` /
`objc2-foundation` 绑定。它软失败：资产损坏只记日志并保留默认图标。

## 构建与运行

依赖：Rust（仓库 toolchain）、Node + pnpm、已构建的 `codesmith` 二进制
（`cargo build -p codesmith-cli`）。

在 checkout 内任意位置一条命令拉起桌面壳（即下面的 3b 步：壳内嵌
`desktop/ui/dist`——缺失时先构建、dist 比壳新时重编壳；release 运行，5 个
进程、不起 vite；后端默认用执行命令的 `codesmith` 本体——`[desktop]
codesmith_path` 可覆盖）。`--dev` 改走完整开发栈（即下面的 2–3 步；:1420
已有 vite 在听则复用、缺 node_modules 时先 install）：

```sh
codesmith ui        # 或：codes ui
codesmith ui --dev  # vite + debug 壳
```

两条命令都是单实例的——两种模式同时只跑一个（advisory 锁在
`$CODESMITH_HOME/desktop/ui.lock`），第二次拉起直接报错退出，不会再开第二个
壳。守卫只在 `ui` 入口：下面裸跑 `cargo run` 或已安装应用不受它约束，两个壳
仍会在 :1421 桥端口上相撞。

```sh
# 1. vendor——仅在上游客户端更新后执行。ui/public/plugins（暂存的 bundle）
#    是 gitignore 的；`pnpm dev` 和 `pnpm build` 每次运行都会重新暂存它和
#    boot 图，全新克隆或 vendor 刷新后不会再跑旧 bundle（缺的 bundle
#    启动时 404，对应插件静默不激活——审批卡就在其中）。
python3 desktop/scripts/vendor_client.py
# 2. 前端
cd desktop/ui && pnpm install && pnpm dev        # vite :1420
# 3. 桌面壳（桥 :1421，自行 spawn codesmith serve --http）
CODESMITH_DESKTOP_CODESMITH=<repo>/target/debug/codesmith \
  cargo run --manifest-path desktop/src-tauri/Cargo.toml
# 3b. 同一个壳，内嵌已构建的 dist——不起 vite（\`codesmith ui\` 默认跑的就是
#     这条）；\`tauri/custom-protocol\` 是让 Tauri 改嵌 frontendDist、不再加载 devUrl 的开关
CODESMITH_DESKTOP_CODESMITH=<repo>/target/debug/codesmith \
  cargo run --release --manifest-path desktop/src-tauri/Cargo.toml --features tauri/custom-protocol
# 发布包（preset=all 查找的目标；desktop/scripts/install_app.sh 一条命令完成
# 构建并安装 /Applications/CodeSmith.app）。必须在 desktop/ 下运行：tauri CLI
# 以 cwd 定位 src-tauri 与前端目录，不认 --manifest-path
cd desktop && cargo tauri build --bundles app
```

### 安装为应用（macOS）

`desktop/scripts/install_app.sh` 构建 bundle（`cargo tauri build --bundles
app`：只出 `.app`、不打 DMG；`beforeBuildCommand` 会重建 `desktop/ui/dist`，
bundle 内嵌当前 UI）并安装为 `/Applications/CodeSmith.app`——正是 CLI
preset `all` 查找的位置——安装方式是先拷到旁边再改名就位。之后可像普通
应用一样从 Finder、Spotlight 或 Dock 打开；`--no-build` 只重装 `target/`
里已有的 bundle。前置条件：装一次 `cargo install tauri-cli --locked`。
bundle 只含壳与 UI：后端是每次启动时解析到的 `codesmith`，所以只改后端
时 `cargo build --release` 后重新打开即可（Cmd+Q 退出——壳会带着后端一起
退出）；改壳或 UI 才需要重跑脚本。

Finder/Dock 启动不是终端启动，壳处理了其中三点差异
（`src-tauri/src/host/codesmith.rs`、`src-tauri/src/lib.rs`）：

- launchd 的 PATH（`/usr/bin:/bin:/usr/sbin:/sbin`）没有 `~/.cargo/bin`，
  未设置 `CODESMITH_DESKTOP_CODESMITH` 时，后端先按 PATH 查找，再查
  `$CARGO_HOME/bin/codesmith`（默认 `~/.cargo/bin/codesmith`，即
  `cargo install` 的落点）——两处都没有仍然 fail-loud；
- 该环境会传给后端、进而传给 agent 跑的每条 shell 命令（`-c`，不是
  login shell）——PATH 里没有 cargo、node、homebrew，rc 文件 export 的变量
  （某个 provider 或搜索工具从环境读的 API key）也一个都到不了——所以
  进程 PATH 恰为 launchd 值时读一次 login shell 的环境（`$SHELL -ilc`，
  3 秒时限；剔除 shell 自身的 `PWD`、`OLDPWD`、`SHLVL`、`_`，不记日志）
  交给后端。终端启动（`codes ui`、从 shell 走 preset `all`）继承真实环境，
  两条路都不走。已知限制：尽力而为——rc 文件慢或坏掉时后端沿用 launchd
  的环境；
- 它的工作目录是 `/`（launchd 的 cwd），不适合作为任何默认目录：桥改以
  home 目录为 cwd，终端面板的 shell、新线程的工作区、隐式默认工作区与
  客户端的 `home` 都落在那里，与 macOS 应用的惯例一致（`codes ui` 仍用
  启动它的目录）。

bundle 内的可执行文件是 `Contents/MacOS/codesmith-desktop`（cargo bin
名；Finder 名称、Dock 与活动监视器显示的都是 CodeSmith）。已安装应用
不拿 `ui.lock`：它与运行中的 `codes ui` 仍会在 :1421 桥端口上相撞。

环境变量：`CODESMITH_DESKTOP_CODESMITH`（后端二进制）、
`CODESMITH_DESKTOP_BRIDGE_PORT`（桥端口）、`CODESMITH_DESKTOP_APP`
（CLI 从哪里拉起应用）。只起浏览器预览（`pnpm dev` 不起壳）时回退到
内存 stub 传输，并显示可见的「离线演示模式」角标。stub 服务全部设置命名
空间——`ui-settings-general`、`locale`、`ui-settings`、`permission`、
`ui-theme`、`ui-conversation`、`ui-chat`——按桥端的 schema 提供内存写入，
所以开关、步进器和菜单选项都能生效，并在关闭设置后保留；权限 catalog 的
标签跟随内存里的语言设置。此外还提供 `session/events` 与空的 `@` 文件源，
让这些页面在无壳时也能渲染。

日志：壳与桥打印到 stderr——开发栈里就是 `codesmith ui` 的终端——桥的每条
诊断行（`codesmith desktop: …`）同时写入 `~/.codesmith/logs/desktop.log`
（`CODESMITH_HOME` 会移动它；行格式 `<pid> <RFC 3339 UTC 时间> <行>`，
不轮转；`CODESMITH_FILE_LOG=off` 关闭该文件）。panic、webview 警告与后端
子进程自身的 stderr 只进终端；后端有自己的 `codesmith.log`。

测试：`cargo test --manifest-path desktop/src-tauri/Cargo.toml`——映射器
（seq/revision 不变量、帧形状）、waterfall 映射、journal page 契约、流 mux
的帧契约与 Origin 闸门；传输契约车道（`host::transport_tests`：真实路由绑
临时端口，用 HTTP/WebSocket 客户端驱动——health、CORS、body 上限、mux 的
Origin 闸门与关闭码、upload/readBytes 路由、真实 mux 上的
`$events` 审批往返、jobs、队列、steer/interrupt、session/follow 快照与
live 分流（journal 记录走 follow 流、running 位走 `$events`）、子代理、
open-in-app 越界栅栏、fork/search、schedule）；真后端主链路车道
（`host::backend_e2e`，`#[ignore]` 门控：先
`cargo build --locked -p codesmith-cli` 构建后端，再
`cargo test --locked --manifest-path desktop/src-tauri/Cargo.toml -- --ignored`——要保持
离线请追加 `--skip real_configured_model`：该过滤掉的那一条 ignored 用例会复制
`~/.codesmith/config.toml` 并消耗一轮真实模型调用。此车道拉起
真实 `serve --http` 子进程对接脚本化 loopback OpenAI 兼容模型，驱动聊天
落定/重放、两种审批结局、排队提示/interrupt 轮、`/compact` 压缩命令——
历史压缩后近期 journal 完整、bridge 重启后重放一致）。

## CLI 集成

`--preset all`（或 `preset = "all"`）把 REPL 入口替换为桌面拉起
（`crates/cli/src/desktop.rs`）：应用查找顺序为 `[desktop] app_path` →
`$CODESMITH_HOME/desktop/codesmith-desktop` → 平台安装位置（macOS 为
`/Applications/CodeSmith.app/Contents/MacOS/codesmith-desktop`）；缺失即
fail-loud 并附构建指引；`[desktop] enabled = false` 显式退出。被拉起的
应用收到指向拉起二进制的 `CODESMITH_DESKTOP_CODESMITH`。

## 已知限制

当前实现的已知限制：

- vendored 副本与上游的同步是手工的（`vendor_client.py` 记录来源
  commit）；没有实时跟踪。
- RPC 面是子集；未实现端点按 `gateway/method-unavailable` 返回错误态，
  不假装成功。会话重命名/复刻/搜索、归档/取消归档、会话置顶与侧栏手动
  排序、提示队列、技能目录、桌面设置文档（主题、字体、回车行为、转录视
  图、语言、开发者工具、新建会话的权限默认值）、基于
  `/v1/automations` 的任务页、控制流投影、计划页（`session/events` + 注入
  `exit_plan_mode` 的计划正文）、权限面（`permissionPresets/catalog` 映
  射线程 mode）、`@` 文件源（`fileReferences/list`）、工作区注册表 +
  目录选择器（`workspace/create|rename|delete|insertBefore`、
  `directoryPicker/list|createDirectory|pick`）、open-in-app 应用目录
  （`open-in-app/apps|open`）、逐消息与会话反馈
  （`messageFeedback/list|put|delete`、`sessionFeedback/record`）、GoalBar
  （`goals/*`，经 `/v1/threads/{id}/goal`）、工作区路径打开/定位
  （`session/openWorkspacePath|canOpenWorkspacePath|workspacePathApplications`）
  以及本地设置文档动作（`settings/openSettingsDocument`）均已接通。
- turn 运行中发出的 prompt 停到运行时线程的队列上
  （`POST /v1/threads/{id}/queue`）：队列坞从 `inbox` 投影渲染它（运行时的
  `queue.updated` 事件，实时推送），排队的 prompt 在运行中的 turn 一结束就按
  FIFO 开始、每个 turn 一条（interrupt 不清队列）。`session/updateQueue` 桥接
  队列坞的三个动作：edit（纯文本；编辑现在**保留**条目的附件——vendored
  队列坞自身对带附件的行仍禁用 Edit）、remove、steer（把条目拉进运行中的
  turn，附件随行）。熬过 `serve` 重启的队列在客户端一观看线程事件流即恢复
  （运行时加载引擎并排空——观看者可以应答该 turn 的审批）；开机不会无人
  值守地触发。排队的 turn 仍使用线程默认值，不带逐 prompt 覆盖项。
- 输入框的附件呈现是 vendored 附件插件（`client-ui-attachment`）：草稿附件
  栏（缩略图、文件卡、重试、移除）、全屏拖放遮罩与消息图片画廊，构建在已
  桥接的上传管线之上。窗口关闭了 Tauri 原生拖放（`dragDropEnabled: false`）：
  wry 的 handler 在 macOS 上认领每一个拖拽会话——包括 webview 内部发起的
  HTML5 拖拽——开着它时侧栏行重排永远收不到 `dragover`/`drop`。关掉后，
  遮罩、输入框的文件拖入与侧栏的工作区/会话行拖拽都走普通 DOM 拖放事件。
  上传进度结构性缺失：vendored 上传运行时的 custom-transport
  钩子（负责把上传改道到桥 origin）按契约丢弃进度回调——而环回上传几十
  毫秒内落定，进度条也不会可见地动。
- Jobs 弹窗（`client-ui-jobs` + job-controller remote）桥到运行时的后台
  任务：`job/list` 以整集 `rows` 帧服务该会话的任务名册（打开期间 2 秒轮
  询），`job/follow` 把任务 timeline 流成输出环（连续 message 增量拼接，
  其余条目各成一行 log——1 秒轮询，以终态 `status` 帧收尾），`job/kill`
  映射到 `POST /v1/tasks/{id}/cancel`（`requested` /
  `already-finished`；未知 id 为 `job/not-found`）。状态映射：
  queued/running → running、completed、failed、canceled → killed。无关联
  线程的任务不属于任何会话，名册不列出。`progress` 取最近的
  `tool_progress` timeline 条目（shell 检查点）；`outputLimitBytes`
  没有运行时可报来源，保持缺席。展开面板把输出按 Markdown 渲染
  （聊天渲染器 `MarkdownText`，经 `client-ui-jobs` 上的 `VENDOR_PATCHES`
  条目落地）：回答文本成为文档（同一 288px 滚动区域），timeline 的
  log 行保持纯文本段落，空输出仍显示无输出提示。同一改动以行为补丁
  条目记录，供下次 vendor 刷新复现。
- 改动审查标签页与轮尾改动文件卡（`client-ui-deliverables`）由线程的持久
  化工具条目供数：`write_file`、`edit_file` 把 unified diff 作为调用结果
  返回，`apply_patch` 返回 JSON 摘要、请求的 hunks 留在调用自身的 `patch`
  参数里（桥按文件头逐段还原），因此三者都能列出计数与对比；它的整文件
  `changes` 形式只列路径、没有对比（运行时没有写前内容可 diff）。失败或
  被拒绝的文件调用没有改动任何东西，不列出。mapper 对每个落定了文件改动
  的 turn 发 `workspace/changes` 日志事件（实时与回放一致）。桥替页面服务
  `/api/changes.summary|diff|open`（及 `/api/present.host|open`）——页面的
  fetch 钩子把页内相对 `/api/…` 路由携到桥 origin。一个 turn 内对同一路径
  的多次编辑折成一行（计数累加；对比取最后一次调用的 hunks——运行时保存
  逐调用 diff，而非 turn 首尾快照）。`changes.open` 把列出的相对路径解析到
  会话工作区，再在系统文件管理器中打开/定位（文件已不存在时 404，成功
  204）；summary 与对比路由应答 `cache-control: no-store`。`present.open`
  （声明文件开启器）按客户端的 `nativeUnavailable` 应答——CodeSmith 没有
  声明文件注册表。卡片/审查标签页的打开、定位控件由 vendored
  `client-ui-open-in-app` 填充（`deliverables.file.actions` /
  `deliverables.review.file.actions`）：`session/canOpenWorkspacePath` 为
  真、`session/workspacePathApplications` 返回空应用目录，因此控件回退到
  “定位”；`session/openWorkspacePath` 规范化后只放行 bridge cwd、已注册
  工作区或已导入线程工作区内的路径（符号链接逃逸为
  `workspace-file/outside-workspace`，文件不存在为
  `workspace-file/not-found`）。文件系统根永远不算根，不论它从哪条路来——
  从 `/` 启动的壳，或注册表缺失时由该 cwd 合成的隐式默认工作区：一个
  包含所有路径的根等于没有栅栏。宿主还服务 open-in-app 目录与启动路由
  （`GET /open-in-app/apps`、`POST /open-in-app/open`）：目录即 vendored
  控件能标注的应用 id——操作系统文件管理器（`finder` / `explorer` /
  `filemanager`）加上按常规位置发现的编辑器、IDE、Git GUI 与终端
  （macOS 的两个 `Applications` 根与系统 Terminal；Linux/Windows 走 PATH
  可执行文件）。发现只解析本机真正持有的启动器；启动时把目录追加到 argv
  （除非某个参数带 `{path}` token，如 `--cd={path}`、
  `--working-directory={path}`），以脱离方式运行并清除名字像密钥的环境
  变量，短暂观察启动是否立即失败，并要求目标为同一工作区栅栏内已存在的
  绝对目录。会话头的“Open In…”控件与工作区行的“在文件夹显示”由此启用。
  macOS 上图标已服务：vendored 控件的图标前缀经 vendor 补丁改为指向桥的
  绝对 URL（`<img>` 加载绕过 transport 的 fetch 钩子，页内相对图标 URL
  会在资源 origin 上 404），`GET /open-in-app/icon/<id>` 回答 bundle icns
  里最大的 PNG 条目——优先主图标 `AppIcon.icns`——按 `image/png` 带
  一天缓存与 mtime:size ETag（`If-None-Match` 命中答 304；`<img>` 加载
  不带 Origin 头，路由与其它宿主路由一样放行无 Origin 请求）。Finder
  （无 bundle）、Linux/Windows 全部条目、以及只含 raw-ARGB 条目的 icns
  答 404，控件渲染自带回退字形；重命名
  或移出常规根的应用不会被发现。
- 侧栏置顶与手动排序是桌面壳自有状态，持久化在
  `~/.codesmith/desktop/workspace.json`，不写回运行时：置顶会话排在分组
  前列（最近置顶在前），手动排序保持相对顺序，从未拖动过的会话按运行时
  近期顺序跟在其后。宿主斜杠命令目录收 `/compact`（经 commands/execute
  桥到运行时的手动压缩：调用必须无参数、无附件；执行结果只代表运行时
  接受了压缩——压缩本身作为异步 turn 运行，由转写节点携带结果；会话忙
  时把运行时的冲突文案作为命令错误通知呈现）与逐会话的模式开关：
  `/mode <agent|plan|yolo|coordinator>`（必须带参数，拼错时以合法取值
  响亮失败）、`/plan [off|message]` 与 `/yolo` 快捷方式，以及 `/permission
  <read-only|workspace-write|danger-full-access>`（同样必须带参数）——各自
  `PATCH /v1/threads/{id}` 的 `mode` 字段，下一 turn 起生效该模式的工具
  面与审批策略。`/plan <message>` 进入计划模式，并把消息（连同输入框附件）
  作为 steer 交给运行中的 turn；会话空闲时则直接开启一个 turn——与上游
  plan-mode 自己的 handler 一致。`read-only` 就是 plan 的预设：选它进入
  计划，选其他预设则是显式退出计划。目录还收 `/goal
  <objective> [budget: N]` 与 `/feedback <text>`，且 `/goal`、`/plan`、
  `/permission`、`/feedback` 行携带 vendored 客户端的内建 definition id
  （`@codesmith/command-goal`、`@codesmith/plan-mode`、
  `@codesmith/permission-presets`、`@codesmith/command-feedback`），因此
  客户端的本地化拼写（`/目标`、`/计划`、`/权限`、`/反馈`）能解析到它们。
  `/model` 走 vendored 客户端自己的贡献（经 session/selectModel 的弹窗，
  已桥接）。会话未选择模型时，composer 拒绝普通消息发送——只报一条提示、
  草稿保留——座位上的「请选择模型」状态不再静默走 provider 默认模型；
  斜杠命令不受影响（选模型正要靠它），被寻址的 subagent 会话没有模型
  座位、也不受此门禁限制。REPL 的其余斜杠命令是 REPL 本地的，不进目录，
  对应 "/" 开头的行照常作为普通 prompt 提交。
- Models 设置页（`client-ui-settings-models`，桥接在 `host::llm` /
  `host::credentials`）：服务一个名为 `llm-pi-ai` 的设置 namespace——
  页面的通用 OpenAI 兼容编辑器正是按这个 namespace 名选布局（其他名字只
  渲染 "unknown" 提示卡）。取值 `{providers: {<route>: {apiKeyEnv?,
  displayName?, api?, baseURL?, models: [...]}}}`，底层读写 config.toml
  （`crates/config` 的 ProvidersToml + `toml_edit` 的外科式写入——注释、
  陌生键与 CLI 拥有的其它表原样保留）：route 是内置 provider slug 或
  `[[providers.custom]]` id；`apiKeyEnv` 是页面自己的 `<ROUTE>_API_KEY`
  推导（不落盘，读时重算；自托管运行时 sglang/vllm/ollama 不带，行就不
  索要 key；自定义路由仅在实际持有凭据时才带——内联 `api_key` 或
  store/env 里的密钥——无 key 的网关因此保持 create card 的
  provider-native auth 姿态，不显示缺 key 红点）；路由的 `models` 是它在
  后端可用模型目录里的行（`GET /v1/models/catalog`；目录里没有的路由把
  config.toml 的单个 `model` 显示为唯一一行），`models` 写入是两次写入——
  config.toml 落盘后整表 `PUT /v1/models/catalog/{route}`，第一行镜像进
  `[providers.<route>]`：`id→model`、`name→display_model`、
  `contextWindow→context_window`、`input 含 image→vision=true`。schema 信封
  带页面要探测的 `providers.<route>.api` 协议 union——即 `CustomApi` 的四个
  协议，按选择器顺序 `openai-completions` / `openai-responses` /
  `anthropic-messages` / `google-gemini`，落盘为条目的 `api`（缺省读作
  `openai-completions`；运行时据此构造该路由的客户端，见下方限制），
  `models[].reasoningEfforts` 刻意缺席：CodeSmith 没有按模型的
  推理档位配置，页面因此隐藏该列而不是让它编辑一个无人读取的字段。
  目录 `llm/listConfigurableProviders` 由 config 生成（16 个内置，显示名取
  `ProviderKind::display_name`——`openai` 路由显示为 `OpenAI`，可指向任意
  OpenAI 兼容端点——加 custom 条目，custom 标 declared=true；已配置的内置
  是添加卡片上方的一行，而不是可添加项），`llm/listProviders` 取自运行时
  `/v1/models`，`llm/discoverModels` 无 baseURL 时以命名路由查运行时目
  录、有 baseURL 时 reqwest 按协议携 key（表单现填的或该路由已存的）GET
  模型列表：OpenAI 两种方言 `{base_url}/models` 配 Bearer，Anthropic
  `{base}/v1/models` 配 `x-api-key`，Gemini `{base}/v1beta/models` 配
  `x-goog-api-key`——粘贴进来的版本后缀会被归一化——读取 `{data:[…]}` 或
  Gemini 的 `{models:[…]}`（只保留支持 `generateContent` 的模型）；这个双
  参数 remote 的 args 按参数名打包，草稿在 `request` 下——`{settingsNs,
  request: {provider?, baseURL?, apiKey?, api?}}`）。`credentials/describe|set|unset` 映射到
  keyring（`crates/secrets`，slot 即 `codesmith login` 的 provider_slot
  小写 slug），describe 只回 `{configured, source?, writable}` 绝不回
  值，set/unset 后推 `credentials/record-updated` 事件帧；`source` 为
  `file` 表示值来自凭据存储（vendored 页面称"本页保存的凭据"的写法，
  不论底层是文件还是系统 keychain），`env` 表示进程环境变量命中。
  describe 还会探测 config.toml 里该路由的内联 `api_key`（custom 条目自
  己的 key，或运行时接受的根 key），命中时回 `{configured: true,
  source: "file", writable: false}`：`source: "file"` 走页面的"已保存凭
  据"文案（留空即用已保存的 key），而不是对 config 文件里的 key 误报
  "检测到环境变量"；`writable: false` 使页面不提供它写存储也无法兑现的
  移除操作。它是运行时的第一 key 来源，页面既不能替换也不能清除它。
  revision 计数存于
  `desktop/settings.json`，过期 `expectedRevision` 以 `settings/conflict`
  拒绝。页面内建 welcome-notice 走的 `ui-settings-general` namespace 也已
  服务（默认值即当前版本号——通知默认隐藏，上游升版后出现一次、自 dismissed
  落盘）。已知限制：模型行的 `maxTokens` 无 config 归宿，带它的写入会被
  拒绝而不是静默丢弃（CodeSmith 由模型的 context window 推导输出上限）；
  目录写入发生在 config.toml 写入之后，目录被拒时镜像的默认模型已经落盘；
  `/v1/models` 立刻列出新行，但运行中的后端解析 `main_model` 用的是启动时
  的目录快照——要选它需重启；`llm/discoverModels` 也因此不再返回端点列出的
  `max_tokens`；config.toml `[providers.<route>] api_key` 里的内联密钥
  读作已配置（绿点，已保存凭据文案），但页面不能替换或移除它，运行时继
  续用内联值——在该路由上从页面输入的 key 会写入存储，却仍被 config 里
  的 key 遮住；
  页面保存的 key 落在凭据存储，且对后端有效：`codesmith serve` 构造引
  擎时按 config.toml → 进程环境 → 凭据存储解析 provider key（内置按
  provider slot，活动 custom 路由按其 `[[providers.custom]]` id）——后
  端启动后保存的 key 在重启后生效，环境变量仍会遮住页面保存的 key
  （页面自己的凭据视图先查存储再查环境变量，所以该路由仍显示为"已保存"
  ——真正发出去的是环境变量里的 key）；
  provider 改动是运行时加载期状态，需重启 serve 才生
  效；手工声明的自定义路由由其 `api` 指定的后端服务——注册表里没有该 id 的
  factory 时，`resolve_llm_client` 通过 `codesmith-providers::custom` 构造，
  无需 `providers.toml` 条目（`anthropic-messages` 路由的 `provider_name`
  报 `anthropic`，即其 shaper 的协议族而非路由 id；Responses 与 Gemini 方
  言不转发 `thinking` 与 `reasoning_effort`——Responses 把自己的档位映射到
  `reasoning.effort`）；页面首启 onboarding 弹窗依赖 `llm-deepseek` namespace（不服务）
  因而永不出现。
- 工作步骤展示（设置 → 通用，`ui-chat.transcriptView`：`compact`、`standard`、
  `detailed`、`verbose`）对从未选择过档位的文档默认 `compact`——默认值由桥接层的
  `host::settings` 解析，vendored 客户端采纳它解析出的值；已保存的档位不会被
  覆盖。已知限制：首个 `settings/describe` 应答到达前，客户端先按 vendored 包
  自带的预到达默认值（`standard`）渲染，随后才落定；vendored 的
  `conversation-nodes` README 描述的是上游 Host（该字段留空），其中「Desktop
  使用 `standard`」在本项目不成立。
- 工作步骤收起时机（设置 → 通用，`ui-chat.collapseTiming`：`completion`、
  `next-input`）对从未选择过的文档默认 `next-input`——默认值同样由桥接层的
  `host::settings` 解析：最近一段对话保持运行时的展示，直到发送下一条消息才
  收起。已保存的时机不会被覆盖。已知限制：首个 `settings/describe` 应答到达前，
  客户端先按 vendored 包自带的预到达默认值（`completion`）渲染，随后才落定。
- 通用设置文档还服务 `locale`（Language 行跨重启持久）、`ui-settings`
  （开发者工具；默认开启，恢复 Trajectory 标签、changed-files 卡片与脚本
  HTML 预览）、紧随其后的「内置浏览器（实验性）」开关（`[features] browser`
  开关，即无头 Chromium 的 `browser` 工具；取值经预设中心 `agentPresets/describe`
  得到，拨动后由 `agentPresets/apply` 把显式键写入 config.toml，因此重启后
  生效——开关旁有此提示）和 `permission`（下条的新会话默认值）。通用页自身的子面全部
  可用：外观（浅色/深色/跟随系统，外加 Catppuccin Mocha、Solarized Light 与
  Ubuntu Dark 三套配色——`theme-settings.ts` 里的 alias token 表，由同一个
  presenter 应用；
  终端 ANSI 16 色仍为 xterm 默认）与排版、展开后的正文字体/代码字体/终端字体、
  工作步骤展示与
  收起、转录视图、语言、快捷键编辑器、繁忙发送行为、性能与用量详略。
  `settings/openSettingsDocument` 在文档不存在时创建它，并用系统默认应用
  打开 `~/.codesmith/desktop/settings.json`（设置头的文档动作）。上游的
  插件/账户设置区仍缺席：CodeSmith 没有插件系统或托管账户，这些页面没有
  后端可接；这也是本设置文档的最终形态——General、Models、Presets、
  快捷键与字体/主题覆盖即是全部范围，新增插件/账户页需要先明确决定同时
  补上对应后端。
- Presets 设置区（`desktop/ui/src/preset-center-plugin.ts`，第四个一方
  插件行）即配置中心：按档位顺序排列的 `simple`/`full`/`experiment` 与
  用户/项目自定义档的档位卡片（写着 `all` 的配置高亮 `full`——别名没有
  卡片）、带逐键恢复的 diy 偏离横幅、带来源徽标
  （基线 / 显式 / 默认）的分组拨盘（模型按角色分组——主模型规划与审查、
  副模型执行；遗留的根级 `model` 键留在只读树里）、功能开关矩阵，以及其余 config.toml
  树的只读视图（含未知键，密钥脱敏）。未设置的拨盘会显示它在运行时
  的实际含义：快照为每个键附带从引擎自身构造器（`LspConfig::default()`、
  `SandboxRuntimeConfig::default()` 等）读出的 `default`，渲染为枚举的
  高亮选项、开关位置或输入框占位文本；运行时也没有默认值的控件显示"未设置"。
  `agentPresets/describe|apply`
  转发到运行时的 `GET/POST /v1/presets[/apply]`
  （`crates/cli/src/preset_center.rs`）；修改是经整文档 `Config` 往返校验
  的 `toml_edit` 外科手术式写入，文件不会落到无效状态，注释保留。逐操作
  即时保存、乐观回滚；`restartPending` 标记运行中的 serve 进程尚未折叠的
  修改（下次启动生效）。Providers 在此只读——该表归 Models 页所有。
  vendored 的逐会话名册（`agentPresets/list`）保持为空：CodeSmith 选择的是
  启动 preset，而非逐会话的 agent 组合。
- 计划模式是完整的桌面面（`client-ui-plan`）：composer 的计划 chip 读
  `plan` 投影（`active` = 线程 mode 为 `plan`），`/plan off` 退出，提交的
  计划渲染为 turn 尾部卡片与右侧栏计划标签页。运行时的 `exit_plan_mode`
  参数 schema 为空、自己读计划文件，因此桥在重放与实时路径上把最近一次
  `write_plan_file` 的正文作为该调用的 `arguments.plan`（中途接入的实时流
  用重放快照 seed mapper）。vendored 卡片还要求 `# 标题`：模型没写标题时
  只在桥上补 `# Plan`，计划文件本身保持原样。运行时把批准的退出记为
  `status` item 而非工具 item，桥据该 item 合成 `exit_plan_mode` 调用
  （item id 即计划的 call id），计划卡与计划资源都从它取数。批准该调用
  会把线程 mode 恢复为会话进入计划前的模式——对应 REPL 的
  `plan_restore_mode`；桥在自己的 mode 写入进入 `plan` 时记下该模式。若桥
  首次看到某线程时它已在 `plan`（别的主机切换过，或桥重启后页面再次批
  准），则没有记录，回退到运行时默认的 `agent`。交接在 turn 结束事件到达
  时执行——运行时的落定保存会覆盖中途发出的 PATCH。运行时拒绝时留给计划
  chip 切换。不会自动提交实现 kickoff。已知限制：没有“请求修改”评
  审语义——审批卡仍是允许/拒绝；从未写过计划文件的 plan-mode turn 不出卡
  片。
- 权限面（`client-ui-permission-presets`）按通用 Agent 的三档预设表把 vendored
  预设选择器映射到线程 mode：`read-only`（线程 mode `plan`）、
  `workspace-write`（`agent`）与 `danger-full-access`（即 CodeSmith 的
  `yolo`，保留选择器的显式风险确认）；`coordinator` 投影为派生值
  `custom`，不进目录、也不可选择。
  `/permission <read-only|workspace-write|danger-full-access>` 与 `/mode`
  并列进入宿主命令目录；一次选择解析成该预设对应的 mode，并落定为同一次
  线程 mode 的 `PATCH`（`permissions` 投影随后跟上）。选择 `read-only`
  进入计划；选择其他预设是显式离开计划的模式切换，同时丢弃 plan 的回归
  记录。同一个 PATCH 携带
  `auto_approve`（`yolo`/`coordinator` 为开，其余为关）：运行时的 prompt
  组装要求这一配对，且从完全权限切到计划模式后退出计划仍须询问用户。旧
  版本遗留的“完全权限但未开 auto_approve”线程在首次 follow 或首次
  prompt 时会被修复。选择器自行本地化内建预设名（目录里 `name` 等于
  `value`，内建之外的名字按标题大小写显示），因此不再有
  `locale.preference` 往返，切换语言在下一次 catalog 拉取/重载时生效。
  通用设置行的 `permission.defaultPreset` 存在 `desktop/settings.json`，
  默认 `workspace-write`；`session/create` 会把它应用到新线程（旧版的
  `agent`/`yolo`/`plan` 值归一化到各自预设，`coordinator` 与其他未知值
  回落到 `workspace-write`）。
- `@` 菜单（`client-ui-reference`）经 `fileReferences/list` 列出工作区文
  件与目录：空 query 列根目录，带路径的 query 列该目录，裸片段在 5 万条上
  限的工作区索引里按上游打分搜索。隐藏项与版本控制/依赖/构建目录被跳过，
  不跟随符号链接；索引按工作区缓存，turn 落定后丢弃。`workingDirectory`
  投影（`thread.workspace`）让文件 chip 与文件链接正确解析；`session/list`
  的每一行携带它自己线程的工作区作为 `cwd`——直接来自运行时
  `/v1/threads/summary` 的行（`workspace` 与状态字段并列，每页一次环回读取），
  因此早先在其他目录启动留下的会话仍会打开正确的工作区文件树、chip 也在
  正确目录解析。
  `sessionReferenceResolver/candidates` 返回空列表：CodeSmith 没有跨会话
  上下文注入能力，菜单只列文件。
- 侧栏工作区与空态选择器是真实的注册表行（`client-ui-workspace` +
  `client-ui-directory-picker-native`）：原生系统选择器选一个宿主目录，
  再经 `workspace/create` 采纳（绝对路径、存在且为目录；已注册路径幂等）。
  vendored 应用内浏览器包仍保留其原语——列出一个绝对宿主目录层级
  （`directoryPicker/list`：只列目录、含隐藏行、面包屑祖先、2,000 行按名
  排序的前缀与 `truncated`）与创建单个子目录（`createDirectory`）——但不再
  组合，且这是本壳的最终方案：与原生选择器一起 boot 会让两个占用者注册到
  同一组目录流槽位、同时打开两套对话框。注册表持久化在
  `~/.codesmith/desktop/workspaces.json`（原子 rename；损坏文件记录日志并
  回落到默认工作区）。桥进程 cwd 是隐式默认工作区（id
  `codesmith-default`）；其余注册在 `create` 时取一个全新的
  `ws_<16 hex>` id——绝不是路径摘要：vendored 客户端会忘掉它见过被删除的
  id，同一目录在旧 id 下重新采纳会一直不可见直到刷新；`rename`、
  `delete`、`insertBefore` 与逐工作区会话顺序均持久化。行上的 `...` 菜单在
  「重命名」之后还有**偏好设置**（`desktop/ui/src/workspace-preferences-plugin.ts`）：
  单独为该工作区指定主模型与副模型，均为模型目录的严格下拉（不可手输）或
  「跟随全局配置」。选择存在 `~/.codesmith/state.db` 的 `workspace_models` 表
  （CLI 的 `/space-main-model` / `/space-assistant-model` 写的也是它；删除注册项
  不会清掉它），经运行时的 `GET/PUT /v1/workspace/models` 读写——桥的
  `workspace/setModels` 存入、`workspace/models` 读回；
  运行时按线程保存模型，所以由桥来落地——工作区新建的会话直接以它创建
  （`session/create` 带上 `model`/`worker_model`），修改时把该工作区分组的每个
  会话 PATCH 到新值（空字符串即恢复全局默认），已有会话随之切换；在输入框
  模型芯片上单独选的模型保留到下次改动工作区偏好为止。未设置的字段跟随全局
  配置。会话按运行时线程自身的 `workspace` 路径分组，而非创建
  顺序：`session/create` 接受 `{workspaceId}`（或 `{cwd}`）并传给
  `/v1/threads`；被复用的空白会话仅在没有 turn 时返回。删除工作区会保留
  目录与会话日志，其会话落到客户端的 Ungrouped 桶。`directoryPicker/pick`
  经 Tauri dialog 插件打开原生系统目录选择器（取消为 `null`；无 Tauri
  句柄的纯桥宿主应答 `directory-picker/unavailable`）。取消不改变任何
  状态；选中的目录经一次 `workspace/create` 采纳，其 `replace` 基线推给
  每个打开的 `workspace/follow` 流，也就是侧栏渲染的那一行。应用内浏览器
  包仍保留 vendored 的 `list`/`createDirectory` 原语，但不 boot（见上）。
- GoalBar（`client-ui-goal`）由 `goal` 投影供数，来源按严格优先级分三层：
  线程引擎驻留时用实时引擎状态（`GET /v1/threads/{id}/goal` 应答
  `loaded:true`）；否则在线程日志里最近一次完成的
  `create_goal`/`update_goal` 工具记录严格更新时用它；再否则用桌面
  `/goal`（或目标条内联编辑）持久化在
  `~/.codesmith/desktop/goals.json` 的命令快照。读取会话不会加载引擎。
  投影携带 `{goal:{id, revision, objective, phase, blockedReason?,
  maxGoalRounds, tokenBudget?}, roundsStarted, createdAt, updatedAt}`；
  `complete` 不渲染，`blocked` 带上运行时的阻塞原因。`goals/get` 返回实时
  `GoalView` 加 `activation`（active 时 `armed`，否则 `disarmed`）；
  `goals/edit|pause|resume|clear` POST 运行时动作（加载引擎，先从日志播种
  active/completed 目标）并推送刷新后的投影。运行时快照没有 goal id，桥用
  创建工具条目的 id（没有则用会话）合成稳定身份并按条目计数版本。
  `goals.json`（按该身份索引；原子改名；坏文件只记日志，绝不静默重置）
  保存桌面 pause/clear overlay 与命令快照。读取路径不加载引擎，但对两种
  回退都会呈现持久化的停止状态，对已加载引擎则就地重新应用；prompt 前的
  reconcile 会先重放该动作，使刚加载（并从日志播种 active 目标）的引擎
  不能在轮次收尾时继续驱动；在此之前还会用命令快照把被驱逐的引擎重新
  播种（幂等 `edit`，目标不变时保留已跑轮次）。已加载的读取会把观察到的
  phase/budget/blocker 回写进快照，因此模型侧的 `complete`/`blocked`
  能熬过驱逐（objective 不同说明是别的写入者，留给日志）；终态快照与
  持久化 clear 都不会被重建。对已驱逐的命令目标
  执行 `pause`/`resume` 时会先重新播种，动作得以生效而不是答“无目标”。
  目标条本身不创建，但宿主 `/goal <objective> [budget: N]` 命令会创建
  （直接 POST 运行时的 `edit` 动作：没有目标时创建，目标不变时保留进度，
  并从 `budget: N` 后缀采纳可选 token 预算——与 REPL 相同的后缀；输入
  字面为 pause/resume/clear 时拒绝创建并指向目标条）。日志与命令快照的
  优先级按墙钟 `updated_ms` 比较；完全相同时命令快照获胜（它是在与之
  同刻的日志条目之后应用到运行时的）。变更强制客户端的比较交换
  （`ref {id, revision}`）：过期或缺失的 ref 答 `goal/stale-revision` 或
  `gateway/arguments-invalid`——即上游 GOAL_STALE_REVISION 防线——且合成
  的 revision 是日志条目计数加持久化 overlay 计数（命令快照就存放在该
  overlay 里），ref 跨桥重启依然有效。已知限制：最后一次已加载读取之后、
  驱逐之前发生的 complete/block 观察不到，下一次 prompt 的 reconcile
  可能把该目标当 active 重新播种；绕过 reconcile 加载引擎的路径（直接
  `goals/*` 变更、外部 HTTP 调用）对命令目标会先看到空状态，直到下一次
  prompt 重新播种（快照本身没有丢）；`/goal` 之后模型再记录目标会开启
  新的日志身份，持有旧 ref 的目标条 CAS 会失败；时钟偏移或日志条目时间
  戳较粗时，可能把实际更晚的条目判给命令快照；引擎逐出后由运行时自行
  启动的排队 turn 若中间没有桌面 prompt，可能抢在 pause 重放前多跑一轮。
  客户端可选的 `maxGoalRounds` 编辑只接受运行时固定上限（25），其他值以
  `goal/rejected` 拒绝，不会静默忽略。
- 全局概览是第一方主面板（`desktop/ui/src/overview-plugin.ts`，第五个第一方
  插件 row）：侧栏入口位于工作区浏览与自动化任务之间，把所有顶层会话按三种
  状态分列——待介入（等待审批、计划待审或等待回答，或出错停止的会话）、
  运行中（agent 仍在工作）、已结束（其余所有跑过的会话，最近一次运行后
  三天内）——每行经 `uiWorkspace.openSession` 打开对话，与工作区行的导航
  一致。页面自身不发 RPC：行来自客户端的 `sessions.list` 目录，状态事实来自
  `uiSession.sessionStatus`（`running` 与 pending interaction）——正是工作区
  行状态点读取的来源，因此侧栏行显示等待时这里就归入待介入。出错停止由桥
  自己上报：经桥 prompt 或被跟随的会话某一轮以运行时的 `error`/`failed`
  状态收尾时，桥在 `$events` 上推一条 `api-session/error`（参数
  `(sessionId, turn.error)`，即客户端 session controller 记为
  `lastAgentError` 的入口），页面把该会话归入待介入、以错误文本作
  tooltip，直到会话再次运行（失败 id 只记在页面内存里，不进 localStorage：
  Session 对象上的那份只落在已物化的 Session 上、随 binding 释放而消失；
  每次 `$events` 连接都会把桥进程仍持有的失败回放进页面，因此标记与桥同寿）。同一失败文本也随该轮的
  `turn/end` 原因（`reason.error`，客户端的 `LlmFailure`）进入对话转录，
  渲染为「本轮运行失败」行（实时与回放一致）。已结束行的「…」菜单提供
  「不再呈现」：记录该行的 `updatedAt` 水位到 localStorage 的
  `cds.overview.dismissed.v1`（经 client-store 的 persist），该行离开概览，
  直到会话再次运行——应用打开期间观察到它重新运行或等待输入即删除记录；
  应用关闭期间跑过的会话因水位变化自行回来。空白（从未运行）、已归档与
  子代理子会话不列出，结束超过三天的会话也不列出。已知限制：出错停止只能
  经桥的读者（经 prompt 的会话的 watcher、follow 流）或其对所见事实的
  `$events` 回放到达页面——在这之外出错的 turn（纯 CLI 会话）在被 follow
  重放其记录前按已结束列出；应用重启后，control baseline 的读取来不及
  重新播种的标记都会忘掉；已结束列只能逐行清理；隐藏期间重命名或置顶的会话保持隐藏
  （水位只跟随 prompt）；中栏窄于 1100px 时三列堆叠。
- coordinator 工单板是第一个第一方 header action
  （`desktop/ui/src/ticket-board-plugin.ts`，独立的第一方 boot row），由
  运行时持久化的 coordinator 工单库
  （`<workspace>/.codesmith/state/tickets.v1.json`，写入方为
  `crates/cli/src/coordinator/tickets.rs`）投影成 `agentTeam`。它复刻上游
  客户端的 shared-task 面板：紧凑触发器带各状态计数、只读弹层、一次只展开
  一行（工单完整目标与 worker 名）。映射沿用运行时看板自己的规则：
  `ready` 报告算已完成；`blocked`/`failed` 或有未回答的问题算待处理并使用
  面板的警告字形（`ready:false`）；其余未结束工单算进行中；已结束且
  `completed` 的保持已完成。读取该文件不会加载引擎，工单板因此能熬过驱逐；
  被跟随的会话每 2s 重读一次并在值变化时推送新的 `agentTeam`，所以不会
  唤醒 coordinator 的 `progress` 报告也会出现。工单板与子代理 catalog
  是两个独立 header action：前者是持久化工作看板，不是会话索引，而
  vendored catalog 词表也没有工单/失败态可承载它。已知限制：stopped、
  failed、dropped 工单不显示（shared-task 词表没有失败态）；看板跟随持久化
  工单而非线程模式，离开 coordinator 后仍会显示该会话已创建的工单；2s 轮询
  就是实时尾巴；工单库原子写入（tmp+rename）但属于 best-effort，写入失败时
  看板停在最后一份持久化记录，直到下一次成功写入；损坏或不可读的工单库不
  渲染看板，而不是伪造错误行。
- 子代理子会话现在是持久化 runtime 线程（`origin = "subagent"`，id 即
  agent id），由引擎的 `ChildSessionJournal` 提供者
  （`crates/agent-runtime/src/child_journal.rs`、
  `crates/cli/src/runtime_threads/subagent_journal.rs`）写入：一次子运行
  就是一个 turn，含 user/assistant/tool-call items 与只追加 JSONL 事件流，
  审批/usage/completion 都记在子会话自己的记录里；父转写仍只收
  completion card。`GET /v1/threads/{id}/subagents` 提供直接子会话目录，
  `POST /v1/subagents/{id}/input` 映射既有 `agent_send_input` steer 接缝，
  `POST /v1/subagents/{id}/cancel` 映射 manager 的 cancel。桥把这些记录投影成
  `subagentCatalog`/`subagentTiming`（以及子会话自身的 `subagent` 身份），
  `session/follow`/`session/page` 接受 vendored 客户端的 subagent address，
  `subagents/prompt`/`subagents/interruptByUser` 分发到上述路由。第一方
  header catalog（`desktop/ui/src/subagent-catalog-plugin.ts`）经
  `uiWorkspace.openSession(address)` 打开子对话；vendored 输入门让 one-shot
  的 composer 保持只读，并拒绝子会话 cancel 路由；continuable 后台子会话经
  `subagents/prompt` 续写。
  子会话面包屑带返回直接父会话的控件
  （`conversation.session.header.lineage`），catalog 不是单向门。面包屑
  文案本身是 session id——`client-ui-conversation` 上的一条
  `VENDOR_PATCHES` 把 vendored 的 `displayTitle`（持久标题，否则项目目录
  名）换成 id，头部与日志指向同一个线程；侧栏行与重命名/归档提示仍保留
  标题。它与工单板保持独立（见上），并使用 vendored primitives 与
  图标——不引入第二份 React，也不复制上游品牌资产。子线程从 `session/list` 过滤，
  catalog 是唯一顶层入口。替换语义：重启把运行中的子会话标为
  `interrupted` 并保留转写，不存在续跑。已知限制：assistant 文本按每次
  落定的模型响应记录，不按流式 delta（mid-step 重连看到的是上一个完成
  步骤）；fork 子会话的 journal 从 assignment 开始，不重放继承的父前缀；
  同名工具的并行调用按启动顺序配对结果；`subagents/prompt` 的 `queue`
  投递按子会话下一步的 steer 接受（子会话是一次连续运行，没有 turn 队列）；
  续写需要父引擎仍加载（被驱逐时答 delivery-unavailable）；父 turn 的
  cancel 只到前台/one-shot 子会话，
  后台子会话按设计持有独立 token，只能经
  `subagents/interruptByUser`/`agent_close`（或重启恢复）停止；脚本
  `spawn_child` 子会话没有 manager 身份，不进 catalog；进程外
  `[subagents] external_provider` 子会话没有本地转写可目录化；子会话事件只服务
  UI/回放，永不进入父模型请求。
- 文档预览与改动文件的打开控件（`client-ui-open-in-app` +
  `client-ui-file-actions`）经既有工作区文件面桥接：
  `session/canOpenWorkspacePath` 为真，`session/workspacePathApplications`
  返回空应用目录（本桌面不注册逐路径应用处理器，控件回退到“定位”），
  `session/openWorkspacePath` 规范化路径后要求其位于 bridge cwd、已注册
  工作区或已导入线程工作区内才打开/定位。File Actions 的 Download 与
  Copy image 走 `workspaceFiles/readBytes` 与浏览器剪贴板；Save as 保持
  隐藏（需要本壳未组合的原生保存对话框），`present.open` 仍为
  `nativeUnavailable`。会话头的“Open In…”控件与工作区行的“在文件夹显示”
  经宿主 open-in-app 目录启动已安装应用（文件管理器排第一）；逐路径的
  `workspacePathApplications` 目录仍为空，因此文件/文档控件渲染“定位”
  动作而非应用菜单。
- 逐消息反馈与 `/feedback` 对话框（`client-ui-message-feedback`）由
  `~/.codesmith/desktop/feedback.json` 的桌面本地 compare-and-set sidecar
  支撑。`messageFeedback/list|put|delete` 校验会话存在、目标为已完成的
  assistant item，并执行 UUID `ifVersion` 比较、上游的 8,192 字节 note 上限与固定
  分类词表；`sessionFeedback/record` 追加会话级记录。Like/Dislike 控件与
  对话框从每次变更的回复更新，`/feedback <text>` 进入宿主命令目录并携带
  `@codesmith/command-feedback` definition id（客户端本地化的 `/反馈`
  别名因此可解析）；vendored 插件只给这一条宿主行的裸调用挂上对话框
  装饰，不会注册第二个菜单贡献。对话框文案改为“反馈只保存在本机”（上游
  原文声称会上传当前对话日志；本壳不上传任何内容）。已知限制：vendored
  面没有实时事件钩子，因此没有跨客户端反馈推送（CAS 回复会让输掉竞争的
  客户端自行对齐，重载后重读 sidecar）；删除会话日志会在 sidecar 留下
  孤儿行。CAS list/put/delete 契约已用 fake runtime 端到端覆盖
  （`host::tests::feedback_dispatch_enforces_the_sidecar_contract`）。
- 消息引用是 vendored 的 `message-quotes` 插件：在转写中选中文本会打开
  引用动作，输入框插入 blockquote 草稿节点，发送后的用户文本把引用行按
  普通 blockquote 渲染。模型收到的是普通 Markdown——不记录引用元数据或
  内容索引。该面纯客户端，桥不增加 RPC。
- 控制流投影还携带 `todos`（最近一次成功的整表 `todo`/`checklist_write`
  调用，工具 `item.started` 时实时推送；单项的
  `todo_add`/`todo_update`/`checklist_add`/`checklist_update` 从结果
  metadata 折叠其快照）、`plan`、`permissions`、
  `workingDirectory`、`goal`（跟随会话的快照与实时 goal 更新；侧栏控制
  基线省略它，因此不会读到别的会话的目标）与 `turnOutline`（每个已开始
  turn 的 seq 与截断的 prompt/response 预览）。`session/projections`
  以一次性基线返回同一组值，供 vendored 控制器的空白会话恢复与重连路径
  使用；follow 快照与 `session/control` 帧仍是实时载体。`contextBreakdown` 与
  `userQuestions` 仍缺席：运行时没有记录逐请求的 system/tools/message
  组成，问题请求也没有 tool-call id 或取消路由。
- 右侧栏终端标签页（`client-ui-sidebar-terminal`，经 `terminal/*`
  remote，`host::terminal`）是桥自己 spawn 的真实用户 shell：
  `terminal/create` 在会话工作区开一个 PTY（`portable-pty`），环境经
  清洗（`TERM=xterm-256color`、`CODESMITH_SESSION_ID`，疑似凭据的变量
  剔除）——每会话上限 8 个，关闭过的身份不可重建，重复 close 幂等。
  `terminal/shells` 以环境默认 shell 打头探测上游候选清单；
  `terminal/environment` 报会话目录与镜像的上游限额（500×200、单条
  输入 64 KiB、每 follower 队列 2 MiB、历史 1000 行）。
  `terminal/attach` 是唯一的双工流：输入走 mux 上行（write/resize 按
  每次附着从 1 连续编号、按序 ack），输入控制权只属于最新附着（被
  降级的附着 ack `read-only`，退出后 `not-running`），每个附着以整屏
  snapshot 开场——一个 vt100 仿真器镜像 PTY，把可见屏序列化为可回放
  的转义序列（即上游 headless xterm 的角色），其上方是宿主自维护的
  剥离转义后的纯文本行环，补上 vt100 视口走不了的滚动历史。输出
  sequence 自 snapshot 起严格连续；follower 队列超过 2 MiB 时该流
  失败，重连重新 snapshot 恢复（上游的恢复模型）。`terminal/retain`
  确认窗口持有（本宿主不做无人值守回收）。`terminal/close` 先向 shell
  进程组发 TERM、宽限期后升级 KILL、等输出排空，然后结束各 follower
  的流。这些是用户的终端，不是模型的——`allow_shell`（模型的 shell
  工具开关）不约束它们。已知限制：终端随桥进程生死（上游 host 进程
  同样如此）；历史行环是剥离文本（可见屏以上没有颜色，且可能重复仍
  可见的行）；`attach` 不携带 `inputWindow`（mux 上行 inbox 按帧数计
  而非字节计——wire 类型对这类载体省略该字段）；`shellPath` 接受任意
  存在的可执行文件而非仅发现清单（本宿主没有沙箱化 subprocess
  provider，页面源门就是边界）；shell 死后仍握着 PTY 的孙进程在排空
  超时后失去的是输出流，不是生命。
- 上游独有概念不仿真：账户/余额与账户设置区（`account/*` 返回未登录形态
  或 null）、插件管理器/市场与设置里的插件清单（Cordis/JS 插件体系在
  CodeSmith 没有对应物）、逐会话 agent presets（`agentPresets/list` 返回
  空名册；CodeSmith 在启动时选择配置 preset——启动 preset 的配置中心即上文
  的 Presets 区——而非逐会话的 agent 组合）、
  右侧栏浏览器标签页（没有用户可见的浏览器会话；终端标签页**已**桥接
  ——见其条目）以及插件条目定制。对应插件不进 boot roster
  或返回空态。workflow-run 面板**已**有数据源：运行时把 `workflow` 工具的
  生命周期写为 `workflow.*` 线程事件（`WorkflowRunRecorder` 接缝——在线、
  全部结局），成功运行的持久记录落在工具条目的
  `metadata.workflow_run`（回放）；映射层把两者折叠为 vendored 客户端的
  `tool-workflow/*` 节点族（运行头、逐成员行——child id 为合成惰性行、
  停止原因）。已知限制：失败运行的节点仅在线（其错误条目落定时不带
  metadata，重载即失）；运行中途重连要等运行落定才见节点（详情光标之前的
  事件不重放）；嵌套运行（子代理自己的 workflow）不记录。（Jobs 弹窗、附件呈现、改动审查
  标签页、右侧栏文件/预览标签页、右侧栏终端标签页、计划页、权限面、
  `@` 文件源、工作区
  选择器/注册表、GoalBar、coordinator 工单板、子代理子会话 catalog、
  打开/定位/文件动作与逐消息反馈面**已**桥接——见各条。）
- 右侧栏文件树与文档预览（`client-ui-sidebar-files` +
  `client-ui-sidebar-documentpreview`，经 `workspaceFiles` remote，
  `host::files`）直接读会话工作区：`workspaceFileScope` 从线程记录解析
  根，`list` 服务单层目录（工作区路径词汇、词法上锁死在根内），`read`
  分页读文本，`stat` 给新鲜度令牌（`mtime:size`），`changes` 是 1 秒
  stat 轮询、推上游的 `ready`/`change` 帧。`readBytes` 以
  multipart/form-data 应答——envelope 顶层带附件清单，其 value 里
  `data: null`，字节作为带 `filename` 的二进制文件 part 随行（没有
  filename 时 Fetch 解析器会按 UTF-8 文本处理而失败），由页面 carrier
  植回（客户端的严格 codec 只接受真 `Uint8Array`）。渲染器为 vendored
  纯 web 集合（markdown、代码、文本、图片、PDF、Excel/CSV）；OFFICE
  渲染器的转换 RPC（`officeToPdf/render`）外呼本机 LibreOffice
  `soffice`（PATH、macOS bundle 或 `CODESMITH_DESKTOP_SOFFICE`），每次
  转换用隔离的 soffice profile——源文件经工作区围栏暂存并复核版本
  令牌（变更答 `source-changed`），PDF 经校验（`%PDF-`/`%%EOF`、大小
  上限）后走 `readBytes` 同款的 multipart 字节附件应答；引擎缺失时答
  线上的 `unavailable` reason，面板渲染本地化的不可用态而非假装成功
  （`officeToPdf/generation` 为进程级 UUID；桥侧无结果缓存——客户端按
  generation+version 缓存）。读取拒绝末段
  符号链接（上游自身的门）。`readBytes` 在定位基准文件（必须位于工作区内）
  之后，从基准文档所在目录解析 `baseFile` 相对目标（上游先 stat 基准文件；
  本桥随后对拼接结果施加同一套词法围栏），因此预览中的相对图片与链接能
  打开目标文件。
- 附件上传已端到端桥接。输入框的上传先暂存在桥里（`fileUploads/upload`
  与原始字节路由 `api/session/uploadFileBinary`，由页面安装的
  `__CODESMITH_FILE_UPLOAD__` 钩子改道到桥的 origin），`session/prompt`
  把暂存回执解析为 runtime turn API 的内联 `attachments[]`。图片以原生
  image 块到达模型（魔数校验、尺寸从头解析）；其余文件经 REPL 同一套
  摄取管道折进消息（内联文本，或模型可按需 `read_file` 的持久存储路径
  引用行）。已结算消息保留缩略图/文件条（runtime 把每个附件记录在 user
  item 上；`session/attachment` 从持久存储取回字节，重启后历史仍可渲染）。
  从访达/桌面拖进输入框是普通 HTML5 拖放：webview 的 `File` 不带宿主路径，
  所以拖入的每个文件（图片与否）都进上传管线，拖入文件夹会被拒绝并提示
  （没有 `@path` 引用——先前的 host-path 桥依赖原生拖放，而原生拖放会让
  行拖拽失效）。限额与缺口：
  单文件 10MB、每条消息 8 个、每条消息文件合计 16 MiB（超出预算的消息在
  发送时以点名预算的业务错误拒绝）、音频/视频拒绝（在上传时以业务错误呈现）；
  回执是内存态——桌面重启丢弃已暂存未发送的上传，需重新附上；无上传进度
  条；无 EXIF 方向修正或图片归一化（字节原样传输）；超出限额的拖入图片
  与其他超限附件同样处理；拖放需要打开且空闲的输入框；回形针选择器与
  真实粘贴仍无路径、照旧上传。
- 任务页：automations 只接受两种 RRULE 形态（`FREQ=HOURLY` 带
  INTERVAL/BYDAY，`FREQ=WEEKLY` 带 BYDAY/BYHOUR/BYMINUTE，按机器本地
  时区求值）。任务页的每日/每周/整小时间隔/cron 形态会编译过去；一次性
  定时、不足一小时的间隔、异时区、其余 cron 形态在创建/编辑时响亮失败，
  而不是静默改期。任务页每次保存都带 `expectedUpdatedAt`；桥把它与存储的
  `updated_at` 比较，不匹配时答 `schedule_conflict`（运行时的 PATCH 不接
  版本号，因此这是 compare-then-PATCH；两步之间落地的写入仍可能获胜）。
  "让模型创建"只打开会话——模型没有注册日程的工具，
  请用手动表单。
- 工具调用的输出增量不流式——vendored 卡片本身也不消费实时输出
  （运行中的卡片显示流光动画，由 `tool/result` 落定），与上游交互一
  致。工具名在桥的事件映射处规范化为 vendored 卡片词汇（`exec_shell`
  → bash 卡、`read_file` → read 卡……）；运行时记录保留 CodeSmith 真
  名。工具条目把参数记入附加的 `metadata.arguments`（被结果自身的元
  数据替换时保留），因此回放的工具调用能渲染参数；无参数记录的回放
  （该字段存在之前的外来 HTTP 客户端回合）回退为 `{}`。
  `toolResults/watch`（轨迹视图的按需取结果）按 seq 回答已落定的
  `tool/result` 线事件——无状态地从线程记录重放推导；映射不到的 seq
  回 `{available:false}` 并挂起。
- Token 计量端到端打通。运行时按"回合"上报 usage；最后一个 agent 条
  目的完成载荷携带它（运行时把这次发射推迟到回合收尾——usage 届时已
  知；回合中途落定则在下一个引擎事件前发射，保持日志顺序），桥再把
  客户端的 usage 样本挂到该条目的 `assistant/message` 上
  （`inputTokens` = 未命中份额、`cacheReadTokens` = 命中份额、
  `totalTokens` = 输入 + 输出），消息 source 带座位上真实的
  (provider, model)——客户端的回合折叠把样本聚成轮尾用量胶囊，实时
  与回放一致（回放把 `turns[].usage` 盖在该轮最后一个落定的 agent 消
  息上）。`sessionStats` 与 `tokenUsage` 投影（输入框的活动/用量
  pill）从持久化记录折出：回合数、步数、LLM/工具耗时、解码 token；
  TTFT 无法从持久化记录分离，投影不报，解码时长用 agent 条目完整跨
  度（偏保守的速度读数）。上下文表的分母由 `contextPressure` 投影里
  的 `contextWindow` 提供，来自 `GET /v1/models` 的逐模型
  `context_window` 估计（运行时估不出时省略——表随之保持隐藏）；
  CodeSmith 不上报缓存写桶，该行永不出现。
- 活动 pill 的实时 agent 并发读数走 `agentActivity` 投影：`running` =
  回合进行中的主 agent 加上 `GET /v1/threads/{id}/subagents` 里
  `status == running` 的子 agent（子会话 journal 的记录，即 REPL 状态行
  的 🤖 计数），`subagents` 只计子 agent 份额。桥在 REPL 重读计数的同
  几个时点重读目录并推送投影：`turn.started`、`agent.spawned` /
  `agent.completed`、`agent_*` 工具调用落定（`agent_cancel` 改记录但
  不发事件）、回合落定（那里整份控制投影刷新），以及每次（重）连接的
  follow 基线；越过回合仍在跑的后台子 agent 继续计入。只要有 agent 在
  跑 pill 就显示该读数（紧凑与详细模式相同），静止时不显示。已知局限：
  目录是持久化 journal，进程中途死掉的子 agent 会一直读作 `running`，
  直到重启把它标为 interrupted。`called` 是整份直接子会话目录——本会话
  调用过的每个子 agent（已结束的也计入）——pill 在有 agent 运行或
  `called > 0` 时把它和实时读数一起显示（`已调用 {count} 次子agent` /
  `{count} subagent calls`）。子 agent 自己的工具调用在父会话里只有
  `agent.progress` 状态文本：桥把每对 `running tool '<name>'` /
  `finished tool '<name>'` 合成一条 `subagent_call` 工具行，`description`
  写作 `<子会话名> · <工具>`（名字取自委派工具的结果 JSON，之前用
  agent id），实时与回放一致。vendored Chat 的过程组标题在运行类目为
  `subagents` 时紧凑模式也保留实时细节，子 agent 的调用在紧凑模式里也
  带归因，而不用展开所有工具细节。
- 用量 pill 的全量 token 与上下文表的提示规模读会话文件的逐轮用量账本
  （`~/.codesmith/sessions/*.json` 的 `metadata.turn_usages`：每次写回
  ——REPL、runtime、ACP——追加一条 provider 样本，随线程 detail 的
  `turn_usages` 带出），因为从转录投影出的轮次自身不带 `usage`；
  尚无会话文件（从未写回）的线程改为其 runtime 轮次 usage 之和。已知
  限制：账本存在之前完成的轮次不计入（会话只保留了合并的
  `total_tokens`）；会话写回失败的轮次同样不计入（其用量进不了账本）。
- 用户问题没有 HTTP 取消路由，未作答的问题 waterfall 等运行时自身的
  截止时间；问题请求不带工具调用 id，输入框的问题卡不渲染倒计时。
- `$events` waterfall 遵循上游 gateway 契约：每条流有自己的
  `clientId`，仍待决的请求会重放给新连接的流，迟到/重复的
  `$events/result` 是幂等 no-op（`delivered:false`，含运行时 404）。决定
  送达后紧跟该请求的 cancel 帧——各个客户端上答题卡的退役靠的就是这一
  帧。瀑布只在首次注册时推送：follow 流与后台 watcher 读的是同一条运行时
  事件尾，二次推送会让客户端的瀑布链双重派发（审批卡活过自己的决定，
  要再点一次才消失）。检测不依赖客户端正在 follow 该会话：每次 prompt
  都为会话挂一个
  后台 watcher（线程事件流），自行把审批/问题浮出来；队列启动的 turn 会
  重新挂上它。watcher 与 follow 循环把每个 envelope 都交给同一个会话级
  reducer（`host::session_state`）：`api-session/status` 翻转、行时间戳
  `api-session/activity` 与 `api-session/error` 每个 turn 边界只推导一次——
  线程 `seq` 已被该会话取过的 envelope 直接丢弃——并刷新边界移动了的
  control 投影（开始时的标题、落定时的上下文压力；未变化的值不推）。因此
  没有客户端 follow 的会话 turn 结束时，全局概览里它也会离开「运行中」列，
  而不是停到打开会话才翻成「已结束」；被 follow 的会话的第二个读者一帧
  不发。随后新打开的 `$events` sink 会收到桥在没有 sink 期间推导出的事实：
  桥亲眼见过运行的会话的 `running` 标志、行时间戳，以及当前未运行会话的
  失败。reducer 是桥进程内存：没有读者挂着时结束的 turn 在其中保持运行，
  直到后续的 list 或 detail 读取纠正它；重启后只从最初的几次读取重新播种。
  早于 watcher 的 prompt（外部 HTTP 客户端、重启前的 turn）仍需要 follow
  流才会实时浮现。
- 桌面会话遵循与所有宿主相同的 shell 规则——由线程的模式决定，没有对应的
  配置键：`agent` 会话有 shell，沙箱约束在工作区内的命令不弹审批卡直接
  运行；`workspace-write` 预设下对工作区内普通文件的写入
  （`write_file`/`edit_file`）同样不弹审批卡，与 REPL 一致。审批卡来自
  工作区之外的路径、`.git/` 与 agent 控制面内的写入、RLM 内核以及沙箱
  约束不住的命令。卡片里的请求文案由运行时按线程的语言书写（线程首条用户
  消息判定出的语言标签）；按钮——拒绝 / 允许一次 / 始终允许——跟随 UI 语言。
  始终允许即 REPL 的 `[a]`：宿主以 `remember: true` 回答 allow，运行时在
  当前进程内记住该调用的族；计划门（`exit_plan_mode`）不提供记住键，与 REPL
  一致。较早版本存下的线程保留其记录的 `allow_shell`，直到它的
  模式被 PATCH。
- 流统一走每客户端一条 WebSocket（`/api/remote.mux`，即 vendored mux
  客户端的协议；一元调用仍是 HTTP POST，与上游一致），因此无论开多少条
  流，一个客户端只占一条桥连接——原 fetch+NDJSON 载体每条流占一个连接，
  会占满 Chromium 单 host 6 连接的池并拖慢刷新。WebSocket 不受 CORS
  约束，故升级握手只放行页面源（无 Origin 的本地客户端与 HTTP 路由一样
  放行）。上行 item 路由到对应的流（侧栏终端的 attach 是唯一的读取方；
  handler 丢弃上行接收端的流照上游未读 inbox 的方式把 item 吞掉），上行
  inbox 打满时该流以 `gateway/uplink-overflow` 失败。mux 不发 ping 心跳
  （环回：页面消失即关闭其
  socket，进而中止其承载的全部流）。
- 输入框的乐观副本靠回显的 `source.rpcId`（客户端发的是 `requestId`）
  退役。运行时把该 id 记在排队条目和落定的 user item 上
  （`metadata.rpc_id`），因此按身份匹配：队列 steer 或 remove 不会把它错挪到
  别的消息上，每个 follow 该会话的客户端看到的都是同一个戳记。
- 输入框的模型座位由会话的 `modelSelection` 投影加共享目录解析：空会话
  的日志以游标 −1 打开（seq 从 0 编号），投影挂进程级 seq 时钟（运行时
  不为切模型记日志事件），控制帧的 `changes` 是 `{key, val}` 数组。座位
  里切模型会持久化线程模型并推送实时投影帧；目录里没有的模型 id 保留
  原 id，座位读作不可路由。
- 桌面离线 E2E 走环回 provider：协议时序用脚本化 mock，真实生成用本地
  真模型——把 Qwen2.5-1.5B-Instruct 从本机 HF 缓存导入 ollama 0.23.2
  （`ollama create` 指向 safetensors 目录，配一份手写的渲染 `.Tools` 的
  模板；已拉取的 `qwen2` 原模板没有 tools 块，端点每回合答 400）。真
  模型普通回合已端到端点验（prompt → 流式 → 落定 → 重放，重放时刻与
  持久记录逐帧一致），两条长期约束仍在：codesmith 首回合约 5 万 token
  的请求超出本机所有本地模型声明的 32k 上下文（ollama 从头截断，模型
  凭幸存的尾部仍能作答）；导入模型的 `<tool_call>` 块只作纯文本返回
  （没有结构化 `tool_calls`），且导入器拒绝 `Qwen3ForCausalLM`——真
  模型工具回合（真实工具调用之上的活审批卡）因此仍未点验。脚本化 mock
  在 wire 层补上了这个缺口：“写文件” prompt 让它流式返回结构化的
  `write_file` 工具调用，审批回合在两层都点验过——桥协议（`$events`
  瀑布到达、`$events/result` 的 allow/deny 送抵 `/v1/approvals/{id}`、
  journal 记下两笔决定、放行的调用写盘而拒绝的那次保持字节不变）和
  活体 UI（审批卡由瀑布渲染、允许一次执行写入、拒绝把否决回喂给模型，
  任一决定后卡片与侧栏待审批徽标都退役；始终允许以 `remember: true` 发出
  同样的 allow）。默认 `workspace-write` 预设下，
  工作区内的 `write_file` 现已直接执行（见上），复现该回合需改用工作区之外的
  路径。
- 去品牌改写是文本级的（审计说明见 `vendor_client.py` 模块注释）：未来
  上游若出现依赖品牌字符串长度的偏移量，脚本不会发现——
  `check_brand.py` 管品牌命中，升级上游 commit 时需人工复核偏移。
- 与上游客户端的像素一致性是人工截图比对
  （`desktop/screenshots/baseline/`），未自动化。我方四张基线（空态/
  fixture × 明暗，1200×800）已捕获；上游对照待人工——2026-11-07 的尝试
  被 Electron 二进制下载失败、上游 host CLI 未构建、本机窗口捕获被系统
  涂黑三重阻断（证据见 `desktop/screenshots/baseline/README.md`）。

## 对齐路线图

桌面端持续向上游客户端的设计收敛：共有功能沿用上游设计、机械换牌
（Logo 与产品命名保持 CodeSmith）。本表是这一收敛的持久跟踪面——
每次 vendor 升级与每个落地的切片都要同步更新；各功能的细节见上文
各条。

| 面板/能力 | 现状 | 下一步 | 决策 |
| --- | --- | --- | --- |
| 侧栏终端标签 | 已桥接 | — | 已落地 |
| 消息引用 | 已桥接（纯客户端 `message-quotes` 插件） | — | 已落地 |
| workflow 运行面板 | 已喂给（运行时 journal + 映射） | — | 已落地 |
| coordinator 工单板 | 第一方 header action，读持久化工单库（2s 轮询） | — | 已落地 |
| 子代理子会话视图 | 已桥接（持久化子线程 + 第一方 header catalog；`ui-subagent` 本身仍不 vendor） | — | 已落地 |
| 插件管理器 / 市场 | 不模拟 | 对接 CodeSmith extensions + Rhai mods | **待产品决策** |
| Agent 预设 | 不模拟 | 对接启动预设体系 | **待产品决策** |
| Office 文档预览 | 已桥接（外呼本机 `soffice`） | — | 已落地 |
| open-in-app 图标 | macOS icns → PNG 已服务 | Linux/Windows 保持字形 | 已落地 |
| goal 持久 CAS | 已落地（变更 ref 防线 + 命令快照跨驱逐/重启） | — | 已落地 |
| 上传进度 | 不做（结构性） | vendored 上传运行时的 transport 钩子按契约丢弃进度回调，且环回上传毫秒级落定——进度条永不会动（见附件条目） | 不做 |
| 像素基线 | 我方四张已捕获（`desktop/screenshots/baseline/`）；上游对照延期 | 解锁：经上游构建版 web 脚手架驱动一个逐像素对齐的 fixture 场景（headless CDP——2026-11-07 的 Electron 与窗口截图两项阻塞对该路线不适用） | 延期 |
| 自动更新 · 欢迎页 · 托盘 | 无 | 桌面壳切片（Tauri updater 等） | 后续可选 |
| 账号 / 平台 · 侧栏浏览器标签 | 不模拟 | — | 不跟进（上游品牌基建；Electron 嵌套 webview 无 wry 对等） |
| vendor 刷新 | pin `8bd07339`；本地 checkout 已推进越过该 pin | 从 pin 的 worktree 重跑 vendor 管线并修复 wire 漂移 | 常设机制 |
