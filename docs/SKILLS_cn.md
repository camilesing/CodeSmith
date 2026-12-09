# 技能

技能（skill）是一个可复用的指令包：一个包含 `SKILL.md` 文件的目录，
教会 CodeSmith 如何执行某个反复出现的工作流、使用某个工具族，或遵循
某个项目约定。技能是声明式 Markdown——无需编译代码，无需注册步骤。
把一个带 `SKILL.md` 的目录放进任意发现位置，下一个会话就会自动识别
它。

CodeSmith 使用渐进式披露来保持上下文精简：会话提示只列出每个技能的
名称、描述和路径（上限 12,000 个字符）。完整的 `SKILL.md` 正文按需
加载——由模型通过 `load_skill` 工具加载，或由你通过 `/skill` 命令
加载。

本文档是完整参考：发现位置、`SKILL.md` 格式、激活路径、命令、社区
安装和故障排查。

## 快速开始

1. 为你的技能创建一个目录：

   ```bash
   mkdir -p ~/.codesmith/skills/release-checklist
   ```

2. 编写一个带 YAML frontmatter 的 `SKILL.md`：

   ```markdown
   ---
   name: release-checklist
   description: Use when cutting a release — walks the full v4 release checklist and gates each step on verification.
   ---

   # Release Checklist

   1. Run `cargo test --workspace` and confirm zero failures.
   2. Update CHANGELOG.md with the new version and today's date.
   3. ... (your steps here)
   ```

3. 重启 REPL（或开启新会话）并验证：

   ```text
   /skills
   ```

你的技能现在出现在模型可见的技能目录和 `/skills` 中，可以用
`/skill release-checklist` 调用。（`Tab` 补全的是命令名而不是技能名，
`/release-checklist` 也不是命令——激活只有 `/skill <name>` 这一条路。）

## 发现目录与优先级

CodeSmith 按顺序扫描以下目录，并合并找到的一切。只扫描实际存在的
目录；当两个技能的 frontmatter `name` 相同时，先命中者胜出。

| # | 作用域 | 目录 |
|---|---|---|
| 1 | workspace | `<workspace>/.agents/skills` |
| 2 | workspace | `<workspace>/skills` |
| 3 | workspace | `<workspace>/.opencode/skills` |
| 4 | workspace | `<workspace>/.claude/skills` |
| 5 | workspace | `<workspace>/.cursor/skills` |
| 6 | workspace | `<workspace>/.codesmith/skills` |
| 7 | global | `~/.agents/skills` |
| 8 | global | `~/.claude/skills` |
| 9 | global | `~/.codesmith/skills`（设置 `CODESMITH_HOME` 时为 `$CODESMITH_HOME/skills`） |

这些跨工具位置（`.agents`、`.opencode`、`.claude`、`.cursor`）意味着
你已为其他代理维护的技能可原样复用——无需复制或建立符号链接。Codex 的目录
不在扫描范围内：用 `codesmith skill link` 带进来（见下文“从其他工具链接
技能”）。

关于目录遍历方式的说明：

- **嵌套布局没问题。** 任何包含 `SKILL.md` 的目录就是一个技能，遍历
  不会深入其下，因此你可以按厂商或类别组织——
  `<root>/<vendor>/<skill>/SKILL.md`——最大深度为 8。隐藏子目录
  （`.git`、缓存）会被跳过；符号链接目录会被跟随。
- **自定义安装目录。** 顶层 `skills_dir` 配置键（默认
  `~/.codesmith/skills`）是技能安装放置新技能的位置。如果
  你把它指到标准集合之外，它会被追加到发现列表。参见
  [CONFIGURATION.md](CONFIGURATION.md)。

## 从其他工具链接技能

Codex 的技能目录不在上表之内。`codesmith skill link` 把它的技能——或任意
目录下的技能——以“每个技能一条符号链接”的方式带进 `~/.codesmith/skills`
（即 `skills_dir` 配置键）：

```bash
codesmith skill link codex claude            # ~/.codex/skills 与 ~/.claude/skills
codesmith skill link ~/shared/skills         # 任意目录
codesmith skill link codex --dry-run         # 只报告，不写入
codesmith skill unlink review                # 按名称移除链接
```

- 来源下每个包含 `SKILL.md` 的目录（含嵌套布局）以自己的目录名建立链接，
  并指向其真实目录，因此本身是链接的来源条目会收敛为一跳。来源本身就是
  单个技能目录时，贡献的就是那一个技能。
- 不覆盖任何东西。技能目录中已存在的名字——无论是目录条目还是某个技能的
  frontmatter `name`——都会被跳过并报告；重复运行会报告 `already linked`。
- 链接是绝对路径：移动来源目录会使链接失效。重新运行不会给失效的链接重新
  指向（它会被跳过并报告）——先用 `skill unlink` 移除，再重新链接。
- `~/.claude/skills` 和 `~/.agents/skills` 本来就是发现根目录，链接它们不会
  改变任何东西——同名冲突时原目录胜出。命令会打印这条说明。
- 技能目录会认 `.trusted` 标记。链接 git 检出内的目录，会让其中提交的标记
  （包括之后提交的）信任该技能的 shell 片段；来源位于检出内时命令会给出
  警告。只链接你信任的检出。
- `/skill uninstall`、`/skill trust` 和 `/skill update` 不会穿透链接。移除
  链接用 `skill unlink`，它绝不会动真实的技能目录。

链接在下个会话（或 `/reload-skills`）生效。

## SKILL.md 格式

一个 `SKILL.md` 是一个 YAML frontmatter 块加一个 Markdown 正文。只有
`name` 是必填的。

```markdown
---
name: my-skill
description: One sentence telling the model when this skill applies.
when_to_use: Trigger hints for the model, shown alongside the description.
allowed-tools: read_file, list_dir, exec_shell
paths:
  - "docs/**/*.md"
version: 1.0.0
---

# My Skill

Instructions for the agent go here.
```

### Frontmatter 字段

| 字段 | 必填 | 含义 |
|---|---|---|
| `name` | 是 | 技能标识符；用于 `/skill <name>` 查找和冲突解析。 |
| `description` | 推荐 | 模型在目录中阅读以判断相关性的一句话。写成"use this when …"的形式。 |
| `when_to_use` | 否 | 额外的触发提示，展示在描述旁边。 |
| `allowed-tools` | 否 | 技能预期使用的工具名，逗号分隔或 YAML 列表。`allowed-tools` 和 `allowed_tools` 两种拼法都接受。 |
| `model` | 否 | 使用此技能的运行的首选模型。 |
| `effort` | 否 | 首选思考强度级别。 |
| `user-invocable` | 否 | `false` 会将技能从 `/skills` 与 `/skill <name>` 中隐藏——它只保持模型可选。默认 `true`。 |
| `paths` | 否 | 条件激活技能的路径 glob（见下文）。 |
| `version` | 否 | 版本字符串；供内置技能升级器和社区安装使用。 |
| `context` | 否 | 执行的上下文提示。 |
| `agent` | 否 | 子代理角色提示（参见 [SUBAGENTS.md](SUBAGENTS.md)）。 |
| `shell` | 否 | 片段的 shell 偏好。 |

值得了解的解析细节：

- 列表字段接受逗号分隔字符串、YAML 块列表或 `[a, b]` 内联列表。长
  描述可使用 YAML 块标量（`>`、`|`，支持 `>-`/`|+` 修整）。
- **纯 Markdown 回退：** 没有 `---` frontmatter 围栏的文件也会被
  接受——第一个 `# Heading` 成为名称，整个文件成为正文。适合快速
  记录，但显式的 `description` 会让自动选择可靠得多。

### 用 `paths` 做条件激活

当技能声明了 `paths` 时，CodeSmith 会将 glob 与当前工作集中的文件
匹配，命中时将该技能作为*匹配条件技能*注入当轮——即使模型从未请求
过它。Glob 语义是 gitignore 风格：以 `/` 分段，段内 `*` 和 `?`，
跨段 `**`（例如 `docs/**/*.md`）。

这适合"只要动了 `ops/` 下的文件，就遵循 runbook"式的技能。

### 编写好的技能正文

- **保持窄域。** 一个技能一个工作流。试图面面俱到的技能什么也选不
  上。
- **告诉模型收集什么证据、避免什么**，而不仅仅是要做什么。
- **保持正文自包含。** 技能激活时正文被原样注入；它不应假设用户的
  消息提供了它自己就能说明的上下文。
- 不要把秘密放进技能——它们是纯文本文件，常通过 git 同步或从第三方
  安装。

## 技能如何激活

共有四条激活路径；对任何已发现的技能都无需额外设置即可工作。

1. **模型自动选择。** 会话提示携带一个 `## Skills` 目录（名称、描述、
   路径）。当你的任务与某个描述匹配时，模型调用 `load_skill` 工具
   读取完整正文，并在本轮余下时间遵循它。
2. **条件路径匹配。** 带有 `paths:` frontmatter 的技能在工作集文件
   匹配时自动注入（见上文）。
3. **手动调用。** `/skill <name>` 在你的下一条消息上激活技能。这是
   唯一的用户调用路径：`/<skill-name>` 不是命令（会落入 REPL 的未知
   命令分支）；`Tab` 只补全已登记的命令名，不补全技能名。被激活技能的渲染正文
   会作为该轮指令前置于你的下一条消息。
4. **HTTP 运行时 API。** `GET /v1/skills` 列出技能，
   `POST /v1/skills/{name}` 启用或禁用一个（持久化到
   `~/.codesmith/skills_state.toml`）。参见 [RUNTIME_API.md](RUNTIME_API.md)。

## 命令参考

| 命令 | 效果 |
|---|---|
| `/skills` | 列出本地发现的技能（名称 + 描述；不显示解析警告）。 |
| `/skills <prefix>` | 按名称前缀过滤本地列表。 |
| `/skills --remote` | 浏览精选社区注册表（而非本地技能）。 |
| `/skills sync` | 拉取注册表索引并把每个精选技能下载到本地缓存（`~/.codesmith/cache/skills/`，ETag 判新鲜）。 |
| `/skill <name>` | 为你的下一条消息激活一个技能。 |
| `/skill new` | 启动内置的 `skill-creator` 技能来搭建新技能。 |
| `/skill install <source>` | 安装一个社区技能（来源形式见下文）。 |
| `/skill update <name>` | 从记录的来源刷新一个已安装技能。 |
| `/skill uninstall <name>` | 移除一个已安装技能（拒绝没有安装标记的技能）。 |
| `/skill trust <name>` | 写入 `.trusted` 标记，解锁该技能的 shell 片段。 |

`install` / `update` / `uninstall` / `trust` 是 `/skill` 的保留子命令
名——本地技能若恰好叫这些名字，无法用该单词直接激活。

## 安装社区技能

`/skill install` 接受三种来源形式：

| 来源形式 | 解析为 |
|---|---|
| `github:owner/repo` | `https://github.com/<owner>/<repo>` 归档（分支 `main`，404 时回退 `master`）。 |
| `https://github.com/owner/repo` | 同上——裸仓库 URL 会被识别。 |
| 任何其他 `http(s)://…` URL | 直接用作 tarball URL。 |
| 其他任何内容 | 精选注册表中的查找键。 |

相关配置，位于 `~/.codesmith/config.toml` 的 `[skills]` 表下：

```toml
[skills]
registry_url = "https://raw.githubusercontent.com/camilesing/codesmith-skills/main/index.json"
max_install_size_bytes = 5_242_880   # 5 MiB default
```

安装受 `[network]` 策略的网络门控（`github.com` 和
`raw.githubusercontent.com` 必须可达；deny 列表中的主机会被拒绝，
默认的 `prompt` 模式把用户敲下 `/skill install` / `/skills sync`
命令本身视为同意）。下载的归档落在 `~/.codesmith/cache/skills/` 并
解包到你的技能目录，同时以 `.installed-from` 标记记录来源，供日后的
更新使用。

### 信任与 shell 片段

技能正文可以以两种形式嵌入 shell 片段：以 <code>```!</code> 开头的
围栏块和内联的 <code>!`command`</code> 反引号片段。对于**不受信任**
的技能，这些在加载时被替换为一个禁用的占位符——模型能看到片段存在
但无法运行。在 `SKILL.md` 旁放置一个 `.trusted` 标记文件即表示该技能
受信任（`/skill trust <name>` 会写入它；删除该文件即撤销）；
受信任的片段随后被透传，并附带通过
`exec_shell` 工具执行的指令，因此常规审批和沙箱策略仍然适用。信任
是按技能划分且需要刻意为之的：在信任一个社区技能之前，先审查它想
运行什么。标记只在 workspace 之外的用户自有根（`~/.codesmith/skills`、
`~/.agents/skills` 等）中生效：workspace 内的根（`.claude/skills`、
`.cursor/skills` 等）由仓库填充，其中自带的标记会被忽略——请把技能
安装到用户目录后再信任。MCP 提示技能（见下文）从不会启用 shell 片段。

## 伴随文件

`SKILL.md` 旁边的所有内容——辅助脚本、模板、参考文档——都是技能的
一部分。当模型通过 `load_skill` 加载技能时，它还会收到这些伴随文件
的列表（不含嵌套子目录），以便打开需要的文件。这是发布技能所依赖
脚本的标准方式：

```text
my-skill/
├── SKILL.md
├── extract_metrics.py
└── template.md
```

## 内置系统技能

首次启动会把一组内置技能安装到 `~/.codesmith/skills`（或旧版
`~/.codesmith/skills`）：`skill-creator`、`delegate`、
`v4-best-practices`、`plugin-creator`、`skill-installer`、
`mcp-builder`、`documents`、`presentations`、`spreadsheets`、`pdf`、
`feishu`、`improve-from-traces`（对你自己的会话记录跑一轮改进
循环）和 `ratchet`（经配置确认的 keep-or-revert 循环，反复运行
improve-from-traces）。内置集合带版本：升级会新增引入的技能，但绝不会重建你
刻意删除的技能。

`/skill new` 激活 `skill-creator`，引导你编写一个格式规范的技能。
暴露提示的 MCP 服务器也会将其提示呈现为技能（标记为 MCP 来源）；
参见 [MCP.md](MCP.md)。

## 故障排查

- **技能不出现在 `/skills`。** 检查目录是否是上述发现位置之一（且
  存在），以及 `SKILL.md` 文件名是否精确。frontmatter 中缺少
  `name`（又没有 `# Heading` 回退）是最常见的原因——`/skills`
  不打印解析警告，请自行检查 frontmatter。
- **错误的技能在名称冲突中胜出。** 发现按表中顺序先命中者胜——
  工作区 `.agents/skills` 中的技能会遮蔽具有相同 `name` 的全局
  `~/.codesmith/skills` 技能。重命名其中一个，或通过
  `POST /v1/skills/{name}` 禁用另一个。
- **Shell 片段显示 "disabled until trusted"。** 审查技能后，运行
  `/skill trust <name>`（或在其 `SKILL.md` 旁放置一个空的 `.trusted`
  标记文件）。
- **技能激活得过于频繁。** 锐化 `description`（模型依据它进行选择），
  或用 `paths:` 加门，使其只在匹配文件时出现。
- **技能对模型可见但不在 `/skills` 中。** 它被标记为
  `user-invocable: false`——该列表只显示用户可调用的技能。

关于 `[skills]` / `skills_dir` 配置面参见 [CONFIGURATION.md](CONFIGURATION.md)；
技能内部机制参见 [ARCHITECTURE.md](ARCHITECTURE.md)。编译型 Rust
扩展（工具、命令、事件处理器）是另一种独立机制，见
[EXTENSIONS.md](EXTENSIONS.md)。
