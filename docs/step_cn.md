# 源码安装后的设置步骤

适用于通过 `cargo install --path crates/cli --locked` 完成安装后，让产物真正可用的全部设置。

## 背景

`cargo install --path crates/cli --locked` 会把 `codesmith` 及其简写别名 `codes` 安装到 `~/.cargo/bin/`（`codes` 是一个只做转发的启动器，参数与退出码原样交给 `codesmith`）。自 0.10.0 起 `codesmith` 就是完整产品：交互 REPL 与 `exec`、`doctor`、`init`、`serve` 等全部子命令都由这一个二进制直接提供，不再有伴生二进制（旧版的 `codesmith-tui` 已在 0.10.0 移除）。

## 步骤 1：验证二进制就位

```bash
which codesmith
codesmith --version
```

## 步骤 2：配置 API key（唯一硬性凭据，三选一）

所有 provider 地位平等，可通过 `--provider` / `CODESMITH_PROVIDER` / `provider = "<id>"` 任选；未配置任何 provider 时回退到 DeepSeek（模型 `deepseek-v4-pro`，base URL `https://api.deepseek.com/beta`）。凭据优先级为 CLI `--api-key` → config 文件 → 环境变量 → 凭据存储（运行时客户端构造；`codesmith auth status` 的探测顺序是 config → 凭据存储 → 环境变量）。

方式 A（推荐，写入 `~/.codesmith/config.toml`）：

```bash
codesmith auth set --provider deepseek
```

方式 B（环境变量）：

```bash
export DEEPSEEK_API_KEY="sk-..."
```

方式 C：首次运行 `codesmith` 时按 onboarding 提示输入（同时会完成 workspace 信任确认）。

切换其他 provider 时使用对应环境变量：`OPENAI_API_KEY`、`ANTHROPIC_API_KEY`、`OPENROUTER_API_KEY`、`NVIDIA_API_KEY`、`MOONSHOT_API_KEY`、`SILICONFLOW_API_KEY`、`VOLCENGINE_API_KEY` 等，完整列表参考 `.env.example` 与 `codesmith auth set --provider <name>`。

注意（openai provider）：`provider = "openai"` 在官方端点（`https://api.openai.com/v1`）的默认模型为 `gpt-5`；若把 `OPENAI_BASE_URL` 指向第三方 OpenAI 兼容网关（例如 `https://open.bigmodel.cn/api/v1`），必须同时显式设置模型——`OPENAI_MODEL`（填网关实际提供的模型，如 `glm-4.6`）、`--model`，或 `~/.codesmith/config.toml` 中 `[providers.openai]` 的 `model`。缺少模型时启动会直接本地报错提示，而不是把默认模型名发给网关、收到 403 `model_access_denied`。

## 步骤 3：验证端到端可用

```bash
codesmith auth status
codesmith doctor          # 完整体检
codesmith exec "hello"    # 一次真实 LLM 调用
```

之后即可进入交互模式：

```bash
codesmith                  # 交互 REPL
codesmith --model auto     # 自动路由模式（README 推荐）
```

## 无需手动准备的内容

- 配置文件 `~/.codesmith/config.toml`：不存在时使用默认值，首次保存时自动创建目录并设置权限 0600；可用 `$CODESMITH_HOME` / `$CODESMITH_CONFIG_PATH` 或 `--config` 覆盖路径，支持项目级覆盖 `<workspace>/.codesmith/config.toml`。
- 状态库 `~/.codesmith/code_smith.db`：按需自动创建。
- 核心 prompt / 子代理模板：编译期已通过 `include_str!` 嵌入二进制，运行时不依赖仓库文件。
- skills 目录（`~/.codesmith/skills`）与 MCP 配置（`~/.codesmith/mcp.json`）：可选，不存在时自动跳过，可由 `codesmith setup` 按需引导创建。
- `~/.cargo/bin`：只要 `cargo` 本身可用即在 PATH 中，无需额外设置。
