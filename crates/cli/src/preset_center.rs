//! Preset & config center — the desktop UI's window onto preset tiers and
//! the full `config.toml`. Exposed over `codesmith serve --http` as
//! `GET /v1/presets` (snapshot) and `POST /v1/presets/apply` (edits); the
//! Tauri bridge forwards both as `agentPresets/describe|apply`.
//!
//! Model: [`snapshot`] describes the *running* fold (`state.config`) plus
//! the *file* layer, and derives per-key provenance without re-running the
//! load pipeline: a key present in the file is `explicit-file` (the only
//! kind the UI may unset); a governed key whose effective value equals the
//! selected tier's baseline is `baseline`; anything else with a value is
//! `explicit-other` (env / CLI flag / project overlay — visible, not
//! editable-away); the rest are `default`.
//!
//! A key's `value` is what the control holds — the next launch's: the file
//! value when the file carries the key, else the fold. The running fold's
//! copy is compared against it for `restartPending`, never presented in its
//! place: doing so made every edit snap back to the startup value on the
//! fresh snapshot, so no other choice could be selected before a restart.
//!
//! Writes are surgical `toml_edit` operations validated by deserializing
//! the whole document into [`crate::config::Config`] before persisting, so
//! the file can never be written invalid, and comments/unknown keys always
//! survive.
//!
//! Known limitations (product decision 2026-11-18):
//! - Edits take effect when the serving process next folds config
//!   (restart); running sessions are unaffected. `restartPending` says so.
//! - No cross-window CAS or push — last writer wins (file writes are
//!   atomic).
//! - The curated catalog is addable from the UI; arbitrary *new* keys are
//!   not (only leaf values already present in the file may be edited
//!   generically — whole-table set/unset is refused so a section's keys
//!   cannot be destroyed), so the UI cannot conjure typo keys. `app_mode`
//!   and `memory_level` are preset-file/session dials, not config.toml
//!   keys, and are not cataloged.
//! - The REPL's `/preset` persists to settings.toml, which the `preset`
//!   key written here outranks — switching tiers from the desktop masks
//!   the REPL selection until the key is unset.

use std::path::Path;

use codesmith_config::config_edit::{doc_set, doc_unset, migrate_former_model_keys};
use codesmith_config::presets::{
    MemoryLevel, PresetCatalog, PresetDefinitionToml, canonicalize_preset_name, former_name_notice,
};
use codesmith_config::write_config_file_private;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use toml_edit::DocumentMut;

use codesmith_agent_runtime::compaction::strategy::BUILTIN_COMPACTION_STRATEGY;
use codesmith_agent_runtime::engine::executor_composition::BUILTIN_TURN_EXECUTOR_ID;

use crate::config::{Config, EditConfig, NetworkPolicyToml, SkillsConfig, SnapshotsConfig};
use crate::sandbox::runtime::{SandboxNetworkConfig, SandboxRuntimeConfig};

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

/// Control shape of a catalog key — drives both the UI widget and write
/// validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Enum {
        options: &'static [&'static str],
    },
    Bool,
    String,
    Secret,
    Int,
    StringList,
    StringMap,
    /// A model id from the available-models catalog (the desktop Models
    /// page's list; `PresetSnapshot::model_catalog`): rendered as a strict
    /// dropdown, and a value the catalog does not list is refused at apply.
    /// Not a static `Enum` — the rows are per-install data.
    Model,
    /// Whole-table passthrough: rendered read-only (dedicated editors own it).
    Table,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeyGroup {
    /// The two-model split of `docs/PRESETS.md`: the primary plans and
    /// reviews (main turn, plan / review children), the secondary executes.
    /// Model dials are grouped by role, not by config slot.
    PrimaryModel,
    SecondaryModel,
    Session,
    Safety,
    Tools,
    Memory,
    Features,
    General,
}

#[derive(Clone)]
pub struct CatalogKey {
    pub path: &'static str,
    pub kind: KeyKind,
    pub group: KeyGroup,
    /// Baselined by the selected preset (fill-if-unset; deviation ⇒ diy).
    pub preset_governed: bool,
    pub read_only: bool,
    pub label_en: &'static str,
    pub label_zh: &'static str,
    pub desc_en: &'static str,
    pub desc_zh: &'static str,
}

const EFFORTS: &[&str] = &["off", "low", "medium", "high", "max", "auto"];
const APPROVALS: &[&str] = &[
    "suggest",
    "suggested",
    "on-request",
    "untrusted",
    "auto",
    "never",
];
const SANDBOX_MODES: &[&str] = &["read-only", "workspace-write", "danger-full-access"];
const NET_DECISIONS: &[&str] = &["allow", "deny", "prompt"];

macro_rules! keys {
    ($( $path:literal, $kind:expr, $group:ident, $gov:literal, $ro:literal,
        $len:literal, $lzh:literal, $den:literal, $dzh:literal );* $(;)?) => {
        &[ $( CatalogKey {
            path: $path, kind: $kind, group: KeyGroup::$group,
            preset_governed: $gov, read_only: $ro,
            label_en: $len, label_zh: $lzh, desc_en: $den, desc_zh: $dzh,
        } ),* ]
    };
}

/// Known feature flags (`codesmith_agent_runtime::features::FEATURES` keys).
const FEATURE_KEYS: &[&str] = &[
    "shell_tool",
    "subagents",
    "web_search",
    "apply_patch",
    "mcp",
    "exec_policy",
    "vision_model",
    "knowledge_on_demand",
    "agent_teams",
    "coordinator_mode",
    "file_freshness",
    "subagent_fanout",
    "browser",
];

pub fn catalog() -> &'static [CatalogKey] {
    static CATALOG: &[CatalogKey] = keys! {
        // -- models, by role ------------------------------------------------
        // The primary plans and reviews; the secondary executes
        // (`docs/PRESETS.md`, two-model split). `main_model` is the
        // row for the main turn: `--model` / `CODESMITH_MODEL` / the project
        // overlay all land there. An explicit value naming a row of the
        // active route's available-models catalog outranks that route's
        // configured default (`Config::default_model`); the Models page
        // owns the catalog. The legacy root `model` key is not
        // cataloged — the running fold never reads it at user level (only the
        // project overlay folds it); it stays visible in the file tree.
        "main_model", KeyKind::Model, PrimaryModel, false, false,
        "Primary model", "主模型",
        "Main-turn model id — plans and reviews; --model / CODESMITH_MODEL land here", "主循环模型 id——负责规划与审查；--model / CODESMITH_MODEL 折叠到此";
        "subagents.worker_model", KeyKind::Model, SecondaryModel, true, false,
        "Secondary model", "副模型",
        "Every executing sub-agent (implementer / worker / verifier / explorer) runs on it; plan / review always inherit the primary — preset subagent_model", "所有执行类子代理（implementer / worker / verifier / explorer）所用模型；plan / review 固定继承主模型——预设 subagent_model";
        // -- session ---------------------------------------------------------
        "provider", KeyKind::String, Session, true, false,
        "Provider", "提供商",
        "Model provider the sessions run on", "会话使用的模型提供商";
        "custom_provider", KeyKind::String, Session, false, false,
        "Custom provider", "自定义提供商",
        "Active custom provider id (overrides provider)", "生效的自定义提供商 id（优先于 provider）";
        "turn_executor", KeyKind::String, Session, false, false,
        "Turn executor", "回合执行器",
        "Main-turn executor id (builtin or a registered factory)", "主回合执行器 id（builtin 或已注册工厂）";
        "reasoning_effort", KeyKind::Enum { options: EFFORTS }, Session, true, false,
        "Reasoning effort", "推理力度",
        "Model reasoning-effort tier", "模型推理力度档位";
        "max_subagents", KeyKind::Int, Session, true, false,
        "Max subagents", "子代理上限",
        "Maximum concurrent in-process subagents", "进程内子代理并发上限";
        "auth_mode", KeyKind::String, Session, false, false,
        "Auth mode", "认证模式",
        "Credential auth mode", "凭据认证模式";
        "output_mode", KeyKind::String, Session, false, false,
        "Output mode", "输出模式",
        "Headless output verbosity", "无头模式输出详细度";
        "log_level", KeyKind::String, Session, false, false,
        "Log level", "日志级别",
        "Log filter level", "日志过滤级别";

        // -- safety ----------------------------------------------------------
        "approval_policy", KeyKind::Enum { options: APPROVALS }, Safety, true, false,
        "Approval policy", "审批策略",
        "When tool calls need user approval", "工具调用何时需要用户审批";
        "sandbox_mode", KeyKind::Enum { options: SANDBOX_MODES }, Safety, true, false,
        "Sandbox mode", "沙箱模式",
        "Launch sandbox policy (per-session presets may tighten)", "启动沙箱策略（每会话可再收紧）";
        "strict_tool_mode", KeyKind::Bool, Safety, true, false,
        "Strict tool mode", "严格工具模式",
        "Force tool_choice and strict function schemas", "强制 tool_choice 与严格函数 schema";
        "network.audit", KeyKind::Bool, Safety, true, false,
        "Network audit", "网络审计",
        "Log one audit line per outbound network call", "每次外联记录一行审计日志";
        "network.default", KeyKind::Enum { options: NET_DECISIONS }, Safety, false, false,
        "Network default", "网络默认决策",
        "Decision for hosts not in allow/deny", "不在允许/拒绝名单中的主机的决策";
        "network.allow", KeyKind::StringList, Safety, false, false,
        "Network allow", "网络允许名单",
        "Always-allowed hosts (.example.com matches subdomains)", "始终允许的主机（.example.com 匹配子域）";
        "network.deny", KeyKind::StringList, Safety, false, false,
        "Network deny", "网络拒绝名单",
        "Always-denied hosts (wins over allow)", "始终拒绝的主机（优先于允许）";
        "network.proxy", KeyKind::StringList, Safety, false, false,
        "Network proxy hosts", "网络代理主机",
        "Hostnames allowed to resolve to trusted proxy ranges", "允许解析到可信代理网段的主机名";
        "sandbox.enabled", KeyKind::Bool, Safety, true, false,
        "Sandbox enabled", "启用沙箱",
        "Structured sandbox master switch", "结构化沙箱总开关";
        "sandbox.fail_if_unavailable", KeyKind::Bool, Safety, false, false,
        "Fail if unavailable", "沙箱不可用即失败",
        "Refuse to run unsandboxed when the backend is missing", "后端缺失时拒绝无沙箱运行";
        "sandbox.enabled_platforms", KeyKind::StringList, Safety, false, false,
        "Sandbox platforms", "沙箱平台",
        "Platforms the sandbox applies on", "启用沙箱的平台";
        "sandbox.excluded_commands", KeyKind::StringList, Safety, false, false,
        "Excluded commands", "豁免命令",
        "Commands that skip the sandbox", "跳过沙箱的命令";
        "sandbox.auto_allow", KeyKind::StringList, Safety, false, false,
        "Auto-allow prefixes", "自动放行前缀",
        "Shell prefixes that never prompt", "不再提示审批的命令前缀";
        "sandbox.prefer_bwrap", KeyKind::Bool, Safety, false, false,
        "Prefer bubblewrap", "优先 bubblewrap",
        "Route exec through bwrap on Linux when present", "Linux 上存在 bwrap 时走 bwrap";
        "sandbox.filesystem.mode", KeyKind::String, Safety, false, false,
        "Filesystem mode", "文件系统模式",
        "Filesystem sandbox policy mode", "文件系统沙箱策略模式";
        "sandbox.filesystem.writable_roots", KeyKind::StringList, Safety, false, false,
        "Writable roots", "可写根",
        "Roots writable inside the sandbox", "沙箱内可写的根路径";
        "sandbox.filesystem.allow_read", KeyKind::StringList, Safety, false, false,
        "Allow read", "允许读取",
        "Extra readable paths", "额外可读路径";
        "sandbox.filesystem.deny_read", KeyKind::StringList, Safety, false, false,
        "Deny read", "拒绝读取",
        "Unreadable paths", "禁止读取的路径";
        "sandbox.filesystem.allow_write", KeyKind::StringList, Safety, false, false,
        "Allow write", "允许写入",
        "Extra writable paths", "额外可写路径";
        "sandbox.filesystem.deny_write", KeyKind::StringList, Safety, false, false,
        "Deny write", "拒绝写入",
        "Unwritable paths", "禁止写入的路径";
        "sandbox.filesystem.exclude_tmpdir", KeyKind::Bool, Safety, false, false,
        "Exclude tmpdir", "排除临时目录",
        "Keep the OS tmpdir out of the sandbox map", "沙箱映射排除系统临时目录";
        "sandbox.filesystem.exclude_slash_tmp", KeyKind::Bool, Safety, false, false,
        "Exclude /tmp", "排除 /tmp",
        "Keep /tmp out of the sandbox map", "沙箱映射排除 /tmp";
        "sandbox.network.enabled", KeyKind::Bool, Safety, false, false,
        "Sandbox network gate", "沙箱网络门",
        "Gate outbound network inside the sandbox", "沙箱内管控外联";
        "sandbox.network.allow_managed_domains_only", KeyKind::Bool, Safety, false, false,
        "Managed domains only", "仅托管域名",
        "Allow only managed domains through the gate", "仅放行托管域名";
        "sandbox.network.allow", KeyKind::StringList, Safety, false, false,
        "Sandbox network allow", "沙箱网络允许",
        "Hosts allowed from the sandbox", "沙箱内允许访问的主机";
        "sandbox.network.deny", KeyKind::StringList, Safety, false, false,
        "Sandbox network deny", "沙箱网络拒绝",
        "Hosts denied from the sandbox", "沙箱内拒绝访问的主机";
        "sandbox_backend", KeyKind::String, Safety, false, false,
        "Sandbox backend", "沙箱后端",
        "External sandbox backend (none | opensandbox)", "外部沙箱后端（none | opensandbox）";
        "sandbox_url", KeyKind::String, Safety, false, false,
        "Sandbox backend URL", "沙箱后端地址",
        "External sandbox backend base URL", "外部沙箱后端 base URL";
        "sandbox_api_key", KeyKind::Secret, Safety, false, false,
        "Sandbox backend key", "沙箱后端密钥",
        "Bearer token for the sandbox backend", "沙箱后端的 Bearer token";

        // -- tools -------------------------------------------------------------
        "tools.progressive_disclosure", KeyKind::Bool, Tools, true, false,
        "Progressive disclosure", "工具渐进披露",
        "Withhold deferred tools, offer via tool_search", "隐藏可延迟工具，按需经 tool_search 提供";
        "tools.always_load", KeyKind::StringList, Tools, false, false,
        "Always-load tools", "常驻工具",
        "Native tools kept loaded outside the core catalog", "核心目录之外常驻加载的原生工具";

        // -- memory & context ---------------------------------------------------
        "memory.enabled", KeyKind::Bool, Memory, true, false,
        "Memory", "持久记忆",
        "Persistent user-level memory", "用户级持久记忆";
        "memory.kod_enabled", KeyKind::Bool, Memory, true, false,
        "Knowledge on demand", "知识按需召回",
        "Kod recall over the memory store", "对记忆库的 kod 召回";
        "context.enabled", KeyKind::Bool, Memory, true, false,
        "Layered context", "分层上下文",
        "Append-only layered context management", "只增分层上下文管理";
        "context.project_pack", KeyKind::Bool, Memory, true, false,
        "Project pack", "项目包",
        "Include the project context pack", "纳入项目上下文包";
        "index.enabled", KeyKind::Bool, Memory, true, false,
        "Code index", "代码索引",
        "Persistent tree-sitter symbol index", "持久 tree-sitter 符号索引";
        "lsp.enabled", KeyKind::Bool, Memory, true, false,
        "LSP diagnostics", "LSP 诊断",
        "Post-edit LSP diagnostics injection", "编辑后注入 LSP 诊断";
        "lsp.include_warnings", KeyKind::Bool, Memory, true, false,
        "LSP warnings", "LSP 警告",
        "Include warning-level diagnostics", "包含 warning 级诊断";
        "snapshots.enabled", KeyKind::Bool, Memory, true, false,
        "Workspace snapshots", "工作区快照",
        "Side-git snapshot per turn", "每回合 side-git 快照";
        "capacity.enabled", KeyKind::Bool, Memory, true, false,
        "Capacity controller", "容量控制器",
        "Capacity-decision analytics and gates", "容量决策分析与门控";
        "auto.cost_saving", KeyKind::Bool, Memory, true, false,
        "Auto cost saving", "自动省成本",
        "Cost-saving bias for --model auto", "--model auto 的省成本倾向";

        // -- features (generated) ---------------------------------------------
        // Placeholder: FEATURE_KEYS rows are appended by `catalog_keys()`.
        // (macro table above stays static; features join below.)

        // -- general -------------------------------------------------------------
        "preset", KeyKind::String, General, false, true,
        "Preset", "预设档位",
        "Selected tier — switch via the tier cards above", "当前档位——用上方档位卡片切换";
        "api_key", KeyKind::Secret, General, false, false,
        "API key", "API 密钥",
        "Root-level provider API key", "根级提供商 API 密钥";
        "base_url", KeyKind::String, General, false, false,
        "Base URL", "服务地址",
        "Root-level API base URL", "根级 API base URL";
        "http_headers", KeyKind::StringMap, General, false, false,
        "HTTP headers", "HTTP 头",
        "Extra headers on model API requests", "模型 API 请求的附加头";
        "telemetry", KeyKind::Bool, General, false, false,
        "Telemetry", "本地遥测",
        "Local-only telemetry events (default off)", "仅本地遥测事件（默认关闭）";
        "compaction.strategy", KeyKind::String, General, false, false,
        "Compaction strategy", "压缩策略",
        "builtin or a mod-registered strategy", "builtin 或 mod 注册的策略";
        "snapshots.max_age_days", KeyKind::Int, General, false, false,
        "Snapshot retention", "快照保留天数",
        "Prune snapshots older than this", "清理早于该天数的快照";
        "edit.parse_gate", KeyKind::Bool, General, false, false,
        "Parse gate", "解析门",
        "Reject writes that break parsing files", "拒绝会破坏文件可解析性的写入";
        "skills.registry_url", KeyKind::String, General, false, false,
        "Skills registry", "技能注册表",
        "Community skill registry index URL", "社区技能注册表索引 URL";
        "skills.max_install_size_bytes", KeyKind::Int, General, false, false,
        "Skill size cap", "技能大小上限",
        "Max uncompressed skill size in bytes", "技能解压后最大字节数";
        "lsp.poll_after_edit_ms", KeyKind::Int, General, false, false,
        "LSP poll delay", "LSP 轮询延迟",
        "Milliseconds to wait for diagnostics after an edit", "编辑后等待诊断的毫秒数";
        "hook_sinks.unix_socket_path", KeyKind::String, General, false, false,
        "Hook sink socket", "钩子汇 socket",
        "Unix socket path for the app-server event sink", "app-server 事件汇的 Unix socket 路径";
        "desktop.enabled", KeyKind::Bool, General, false, false,
        "Desktop UI", "桌面界面",
        "Launch the desktop app on preset all", "preset 为 all 时启动桌面应用";
        "rhai_loop", KeyKind::Table, General, false, true,
        "Rhai loop", "Rhai 循环",
        "Script-loop settings (advanced)", "脚本循环设置（高级）";
        "providers", KeyKind::Table, General, false, true,
        "Providers", "提供商表",
        "Edit provider endpoints on the Models page", "在 Models 页编辑提供商端点";
    };
    // The static table plus the generated feature rows, joined once.
    static JOINED: std::sync::OnceLock<Vec<CatalogKey>> = std::sync::OnceLock::new();
    JOINED
        .get_or_init(|| {
            let mut all: Vec<CatalogKey> = CATALOG.to_vec();
            for key in FEATURE_KEYS {
                all.push(CatalogKey {
                    path: Box::leak(format!("features.{key}").into_boxed_str()),
                    kind: KeyKind::Bool,
                    group: KeyGroup::Features,
                    preset_governed: true,
                    read_only: false,
                    label_en: key,
                    label_zh: key,
                    desc_en: "Feature flag (preset-governed baseline)",
                    desc_zh: "功能开关（preset 管辖基线）",
                });
            }
            all
        })
        .as_slice()
}

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TierView {
    pub name: String,
    pub description: String,
    /// builtin | user | project
    pub source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeySource {
    ExplicitFile,
    ExplicitOther,
    Baseline,
    Default,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineView {
    pub tier: String,
    pub value: Json,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyStateView {
    pub path: String,
    pub group: KeyGroup,
    pub preset_governed: bool,
    pub read_only: bool,
    pub secret: bool,
    pub kind: &'static str,
    pub options: Option<&'static [&'static str]>,
    pub label_en: String,
    pub label_zh: String,
    pub desc_en: String,
    pub desc_zh: String,
    /// The value the control holds — the next launch's: the file value when
    /// the file carries the key, else the fold (masked for secrets: null +
    /// `set`).
    pub value: Json,
    /// What the runtime resolves when the key is unset ([`runtime_default`])
    /// — null where the runtime has no opinion. Presented so an unset dial
    /// can show what it means in practice instead of a blank.
    pub default: Json,
    /// Whether a secret/path currently holds a value.
    pub set: bool,
    pub source: KeySource,
    pub baselines: Vec<BaselineView>,
    /// UI may remove the explicit override (explicit-file, not read-only).
    pub resettable: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionView {
    pub selected: String,
    /// builtin | config | settings | default — resolved like startup does.
    pub selected_source: String,
    /// The tier name, or `diy` when explicit config deviates.
    pub effective: String,
    /// Governed keys whose explicit file value differs from the baseline.
    pub deviated: Vec<String>,
}

/// One available-models row as the preset center's pickers list it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogView {
    /// Route id: a builtin provider slug or a `[[providers.custom]]` id.
    pub provider: String,
    /// Model id as the route's endpoint names it — the value a `model`-kind
    /// key stores.
    pub model_id: String,
    /// Presentation name, when the Models page gave one.
    pub display_name: Option<String>,
}

impl From<&codesmith_state::AvailableModel> for ModelCatalogView {
    fn from(row: &codesmith_state::AvailableModel) -> Self {
        Self {
            provider: row.provider.clone(),
            model_id: row.model_id.clone(),
            display_name: row.display_name.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PresetSnapshot {
    pub tiers: Vec<TierView>,
    pub selection: SelectionView,
    pub keys: Vec<KeyStateView>,
    /// The available-models catalog the `model`-kind keys pick from, in
    /// stored order (providers lexical, each provider's rows with its default
    /// first): the Models page's rows, plus config.toml's single
    /// `[providers.<route>] model` for a route it cataloged none for
    /// (`runtime_api::read_model_catalog`). Empty when neither names a model
    /// — the pickers are then empty and a model write is refused.
    pub model_catalog: Vec<ModelCatalogView>,
    /// Raw user config.toml as a JSON tree (unknown keys visible, secrets
    /// masked) — the generic editor's data.
    pub file_tree: Json,
    pub restart_pending: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum PresetOp {
    SelectPreset { name: String },
    Set { path: String, value: Json },
    Unset { path: String },
}

#[derive(Debug)]
pub struct ApplyError {
    pub code: &'static str,
    pub message: String,
}

impl ApplyError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------

/// Read the config file, treating an absent file as empty. Any other IO
/// error (permissions, EIO, a directory at the path) fails loud: silently
/// proceeding would present a phantom empty file — and in `apply`, write
/// ops applied to that phantom back over the real one.
fn read_config_or_empty(config_path: &Path) -> std::io::Result<String> {
    match std::fs::read_to_string(config_path) {
        Ok(text) => Ok(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(err),
    }
}

/// An item as JSON. `path` is the item's dotted path in the document:
/// secrets mask by it and nothing else decides; `None` renders everything in
/// clear — for comparisons only, never for the served file tree.
fn edit_to_json(item: &toml_edit::Item, path: Option<&str>) -> Json {
    use toml_edit::Item;
    match item {
        Item::None | Item::Table(_) | Item::ArrayOfTables(_) => Json::Null,
        Item::Value(value) => value_to_json(value, path),
    }
}

/// A value as JSON, masking a string leaf whose dotted path is a secret. An
/// inline table's members sit under its path — `providers.openai = { api_key
/// = … }` masks exactly like `[providers.openai]` does; an array's elements
/// reuse the parent path, the way every `[[providers.custom]]` entry answers
/// to `providers.custom`.
fn value_to_json(value: &toml_edit::Value, path: Option<&str>) -> Json {
    use toml_edit::Value;
    let masked = path.is_some_and(is_secret_path);
    match value {
        Value::String(_) if masked => Json::String("•••".to_string()),
        Value::String(s) => Json::String(s.value().to_string()),
        Value::Integer(i) => Json::Number((*i.value()).into()),
        Value::Float(f) => serde_json::Number::from_f64(*f.value())
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Value::Boolean(b) => Json::Bool(*b.value()),
        Value::Datetime(d) => Json::String(d.to_string()),
        Value::Array(items) => Json::Array(items.iter().map(|v| value_to_json(v, path)).collect()),
        Value::InlineTable(table) => {
            let mut map = serde_json::Map::new();
            for (key, val) in table.iter() {
                let member = path.map(|path| format!("{path}.{key}"));
                map.insert(key.to_string(), value_to_json(val, member.as_deref()));
            }
            Json::Object(map)
        }
    }
}

/// Where a dotted path's walk ended: a regular item, or a value inside an
/// inline table (which has items of type `Value`, not `Item`).
enum Walked<'a> {
    Item(&'a toml_edit::Item),
    Inline(&'a toml_edit::Value),
}

/// Look a dotted path up in a parsed document, descending both real tables
/// and inline tables.
fn doc_walk<'a>(doc: &'a DocumentMut, path: &str) -> Option<Walked<'a>> {
    fn walk_table<'a>(table: &'a toml_edit::Table, segments: &[&str]) -> Option<Walked<'a>> {
        let (head, rest) = segments.split_first()?;
        match table.get(head)? {
            // `rest.is_empty()` first: a path may legitimately end on a
            // table — returning it (not recursing into nothing) is what
            // lets whole-table targets be seen and refused by `apply`.
            item if rest.is_empty() => Some(Walked::Item(item)),
            toml_edit::Item::Table(nested) => walk_table(nested, rest),
            toml_edit::Item::Value(toml_edit::Value::InlineTable(inline)) => {
                walk_inline(inline, rest)
            }
            _ => None,
        }
    }
    fn walk_inline<'a>(
        inline: &'a toml_edit::InlineTable,
        segments: &[&str],
    ) -> Option<Walked<'a>> {
        let (head, rest) = segments.split_first()?;
        let value = inline.get(head)?;
        match value {
            v if rest.is_empty() => Some(Walked::Inline(v)),
            toml_edit::Value::InlineTable(nested) => walk_inline(nested, rest),
            _ => None,
        }
    }
    let segments: Vec<&str> = path.split('.').collect();
    walk_table(doc.as_table(), &segments)
}

/// JSON view of a dotted path in the document (unmasked — callers decide).
fn doc_lookup_json(doc: &DocumentMut, path: &str) -> Option<Json> {
    match doc_walk(doc, path)? {
        Walked::Item(toml_edit::Item::None) => None,
        Walked::Item(toml_edit::Item::Table(table)) => Some(table_to_json(table, path)),
        Walked::Item(other) => Some(edit_to_json(other, None)),
        Walked::Inline(value) => Some(value_to_json(value, None)),
    }
}

/// Whether a dotted path exists in the document.
fn doc_has(doc: &DocumentMut, path: &str) -> bool {
    doc_walk(doc, path).is_some()
}

/// Refuse ops whose target addresses a whole table (real table or array of
/// tables): a set would overwrite every key under it with one value, an
/// unset would drop them all. Cataloged tables (`rhai_loop`, `providers`)
/// and unknown sections alike — generic edits and resets touch leaves only.
fn refuse_table_target(doc: &DocumentMut, path: &str) -> Result<(), ApplyError> {
    if matches!(
        doc_walk(doc, path),
        Some(Walked::Item(toml_edit::Item::Table(_)))
            | Some(Walked::Item(toml_edit::Item::ArrayOfTables(_)))
    ) {
        return Err(ApplyError::new(
            "read_only",
            format!("{path:?} addresses a whole table; edit its keys individually"),
        ));
    }
    Ok(())
}

/// Render a document table as a JSON tree for the generic editor, masking
/// secret paths (path-aware so nested secrets mask too).
fn table_to_json(table: &toml_edit::Table, prefix: &str) -> Json {
    let mut map = serde_json::Map::new();
    for (key, item) in table.iter() {
        let path = if prefix.is_empty() {
            key.to_string()
        } else {
            format!("{prefix}.{key}")
        };
        let value = match item {
            toml_edit::Item::None => continue,
            toml_edit::Item::Table(nested) => table_to_json(nested, &path),
            toml_edit::Item::ArrayOfTables(tables) => Json::Array(
                tables
                    .iter()
                    .map(|nested| table_to_json(nested, &path))
                    .collect(),
            ),
            other => edit_to_json(other, Some(&path)),
        };
        map.insert(key.to_string(), value);
    }
    Json::Object(map)
}

/// Paths whose file-tree values are masked (they are secrets). Any leaf
/// named `api_key` masks — provider credentials live at
/// `providers.<id>.api_key` and inside `[[providers.custom]]` entries, not
/// just at the root — and so does every string under an `http_headers`
/// table (`Authorization = "Bearer <token>"`, `x-api-key`), at the root and
/// under `providers.<id>`: the values rode the preset snapshot and the file
/// tree in clear.
fn is_secret_path(path: &str) -> bool {
    path == "sandbox_api_key"
        || path == "api_key"
        || path.ends_with(".api_key")
        || path.split('.').any(|segment| segment == "http_headers")
}

/// The selected preset's baseline value for a governed path, if the tier
/// expresses one (memory_level derives both memory dials, mirroring
/// `apply_to_config`).
fn definition_baseline(definition: &PresetDefinitionToml, path: &str) -> Option<Json> {
    let bool_of = |v: Option<bool>| v.map(Json::Bool);
    let str_of = |v: Option<&str>| v.map(|s| Json::String(s.to_string()));
    match path {
        "provider" => str_of(definition.provider.as_deref()),
        "reasoning_effort" => str_of(definition.reasoning_effort.as_deref()),
        "approval_policy" => str_of(definition.approval_policy.as_deref()),
        "sandbox_mode" => str_of(definition.sandbox_mode.as_deref()),
        "max_subagents" => definition.max_subagents.map(|n| Json::Number(n.into())),
        "subagents.worker_model" => str_of(definition.subagent_model.as_deref()),
        "tools.progressive_disclosure" => bool_of(definition.tools_progressive_disclosure),
        "index.enabled" => bool_of(definition.index_enabled),
        "lsp.enabled" => bool_of(definition.lsp_enabled),
        "lsp.include_warnings" => bool_of(definition.lsp_include_warnings),
        "snapshots.enabled" => bool_of(definition.snapshots_enabled),
        "sandbox.enabled" => bool_of(definition.sandbox_enabled),
        "context.enabled" => bool_of(definition.context_enabled),
        "context.project_pack" => bool_of(definition.context_project_pack),
        "capacity.enabled" => bool_of(definition.capacity_enabled),
        "auto.cost_saving" => bool_of(definition.auto_cost_saving),
        "network.audit" => bool_of(definition.network_audit),
        "strict_tool_mode" => bool_of(definition.strict_tool_mode),
        "memory.enabled" | "memory.kod_enabled" => {
            let derived = definition
                .memory_level
                .as_deref()
                .and_then(MemoryLevel::from_setting);
            match path {
                "memory.enabled" => definition.memory_enabled.or(match derived? {
                    MemoryLevel::Goldfish => Some(false),
                    _ => Some(true),
                }),
                _ => definition.memory_kod_enabled.or(match derived? {
                    MemoryLevel::Elephant => Some(true),
                    _ => Some(false),
                }),
            }
            .map(Json::Bool)
        }
        _ => path.strip_prefix("features.").and_then(|feature| {
            definition
                .features
                .as_ref()
                .and_then(|map| map.get(feature))
                .map(|b| Json::Bool(*b))
        }),
    }
}

/// Catalog paths the folded CLI [`Config`] does not carry — file-layer
/// keys read at load time elsewhere (`ConfigToml` / headless flags; the
/// app-server for the hook sink socket). Their snapshot value comes from the
/// file itself.
const NON_RUNTIME_KEYS: &[&str] = &["output_mode", "log_level", "hook_sinks.unix_socket_path"];

/// Effective value of a catalog path in the running (folded) config.
/// `None` ⇒ key unset (`null` on the wire, `set: false`).
fn effective_value(config: &Config, path: &str) -> Option<Json> {
    let s = |v: Option<&str>| v.map(|v| Json::String(v.to_string()));
    let b = |v: Option<bool>| v.map(Json::Bool);
    let list = |v: Option<&Vec<String>>| {
        v.map(|items| Json::Array(items.iter().map(|i| Json::String(i.clone())).collect()))
    };
    match path {
        "provider" => s(config.provider.as_deref()),
        "custom_provider" => s(config.custom_provider.as_deref()),
        "turn_executor" => s(config.turn_executor.as_deref()),
        "main_model" => s(config.main_model.as_deref()),
        "reasoning_effort" => s(config.reasoning_effort.as_deref()),
        "max_subagents" => config
            .max_subagents
            .map(|n| Json::Number(serde_json::Number::from(n as u64))),
        "subagents.worker_model" => s(config
            .subagents
            .as_ref()
            .and_then(|subagents| subagents.worker_model.as_deref())),
        "auth_mode" => s(config.auth_mode.as_deref()),
        "output_mode" => None, // NON_RUNTIME_KEYS: file-layer value
        "log_level" => None,   // NON_RUNTIME_KEYS: file-layer value
        "approval_policy" => s(config.approval_policy.as_deref()),
        "sandbox_mode" => s(config.sandbox_mode.as_deref()),
        "strict_tool_mode" => b(config.strict_tool_mode),
        "api_key" => config.api_key.as_ref().map(|_| Json::Null),
        "base_url" => s(config.base_url.as_deref()),
        // Header names stay visible so the dial can be edited; the values are
        // credentials (`Authorization`, `x-api-key`) and mask like `api_key`.
        "http_headers" => config.http_headers.as_ref().map(|headers| {
            Json::Object(
                headers
                    .keys()
                    .map(|k| (k.clone(), Json::String("•••".to_string())))
                    .collect(),
            )
        }),
        "telemetry" => b(config.telemetry),
        "compaction.strategy" => s(config
            .compaction
            .as_ref()
            .and_then(|c| c.strategy.as_deref())),
        "snapshots.enabled" => b(config.snapshots.as_ref().and_then(|s| s.enabled)),
        "snapshots.max_age_days" => config
            .snapshots
            .as_ref()
            .map(|s| Json::Number(serde_json::Number::from(s.max_age_days))),
        "edit.parse_gate" => b(config.edit.as_ref().and_then(|e| e.parse_gate)),
        "skills.registry_url" => s(config
            .skills
            .as_ref()
            .and_then(|s| s.registry_url.as_deref())),
        "skills.max_install_size_bytes" => config
            .skills
            .as_ref()
            .and_then(|s| s.max_install_size_bytes)
            .map(|n| Json::Number(n.into())),
        "lsp.enabled" => b(config.lsp.as_ref().and_then(|l| l.enabled)),
        "lsp.include_warnings" => b(config.lsp.as_ref().and_then(|l| l.include_warnings)),
        "lsp.poll_after_edit_ms" => config
            .lsp
            .as_ref()
            .and_then(|l| l.poll_after_edit_ms)
            .map(|n| Json::Number(n.into())),
        "desktop.enabled" => b(config.desktop.as_ref().and_then(|d| d.enabled)),
        "tools.progressive_disclosure" => {
            b(config.tools.as_ref().and_then(|t| t.progressive_disclosure))
        }
        "tools.always_load" => list(config.tools.as_ref().map(|t| &t.always_load)),
        "memory.enabled" => b(config.memory.as_ref().and_then(|m| m.enabled)),
        "memory.kod_enabled" => b(config.memory.as_ref().and_then(|m| m.kod_enabled)),
        "context.enabled" => b(config.context.enabled),
        "context.project_pack" => b(config.context.project_pack),
        "index.enabled" => b(config.index.as_ref().and_then(|i| i.enabled)),
        "capacity.enabled" => b(config.capacity.as_ref().and_then(|c| c.enabled)),
        "auto.cost_saving" => b(config.auto.as_ref().and_then(|a| a.cost_saving)),
        "network.audit" => b(config.network.as_ref().and_then(|n| n.audit)),
        "network.default" => s(config.network.as_ref().map(|n| n.default.as_str())),
        "network.allow" => list(config.network.as_ref().map(|n| &n.allow)),
        "network.deny" => list(config.network.as_ref().map(|n| &n.deny)),
        "network.proxy" => list(config.network.as_ref().map(|n| &n.proxy)),
        "sandbox.enabled" => b(config.sandbox.as_ref().and_then(|s| s.enabled)),
        "sandbox.fail_if_unavailable" => {
            b(config.sandbox.as_ref().and_then(|s| s.fail_if_unavailable))
        }
        "sandbox.enabled_platforms" => list(
            config
                .sandbox
                .as_ref()
                .and_then(|s| s.enabled_platforms.as_ref()),
        ),
        "sandbox.excluded_commands" => list(
            config
                .sandbox
                .as_ref()
                .and_then(|s| s.excluded_commands.as_ref()),
        ),
        "sandbox.auto_allow" => list(config.sandbox.as_ref().and_then(|s| s.auto_allow.as_ref())),
        "sandbox.prefer_bwrap" => b(config.sandbox.as_ref().and_then(|s| s.prefer_bwrap)),
        "sandbox.filesystem.mode" => s(config
            .sandbox
            .as_ref()
            .and_then(|s| s.filesystem.as_ref())
            .and_then(|f| f.mode.as_deref())),
        "sandbox.filesystem.writable_roots" => list(
            config
                .sandbox
                .as_ref()
                .and_then(|s| s.filesystem.as_ref())
                .and_then(|f| f.writable_roots.as_ref()),
        ),
        "sandbox.filesystem.allow_read" => list(
            config
                .sandbox
                .as_ref()
                .and_then(|s| s.filesystem.as_ref())
                .and_then(|f| f.allow_read.as_ref()),
        ),
        "sandbox.filesystem.deny_read" => list(
            config
                .sandbox
                .as_ref()
                .and_then(|s| s.filesystem.as_ref())
                .and_then(|f| f.deny_read.as_ref()),
        ),
        "sandbox.filesystem.allow_write" => list(
            config
                .sandbox
                .as_ref()
                .and_then(|s| s.filesystem.as_ref())
                .and_then(|f| f.allow_write.as_ref()),
        ),
        "sandbox.filesystem.deny_write" => list(
            config
                .sandbox
                .as_ref()
                .and_then(|s| s.filesystem.as_ref())
                .and_then(|f| f.deny_write.as_ref()),
        ),
        "sandbox.filesystem.exclude_tmpdir" => b(config
            .sandbox
            .as_ref()
            .and_then(|s| s.filesystem.as_ref())
            .and_then(|f| f.exclude_tmpdir)),
        "sandbox.filesystem.exclude_slash_tmp" => b(config
            .sandbox
            .as_ref()
            .and_then(|s| s.filesystem.as_ref())
            .and_then(|f| f.exclude_slash_tmp)),
        "sandbox.network.enabled" => b(config
            .sandbox
            .as_ref()
            .and_then(|s| s.network.as_ref())
            .and_then(|n| n.enabled)),
        "sandbox.network.allow_managed_domains_only" => b(config
            .sandbox
            .as_ref()
            .and_then(|s| s.network.as_ref())
            .and_then(|n| n.allow_managed_domains_only)),
        "sandbox.network.allow" => list(
            config
                .sandbox
                .as_ref()
                .and_then(|s| s.network.as_ref())
                .and_then(|n| n.allow.as_ref()),
        ),
        "sandbox.network.deny" => list(
            config
                .sandbox
                .as_ref()
                .and_then(|s| s.network.as_ref())
                .and_then(|n| n.deny.as_ref()),
        ),
        "sandbox_backend" => s(config.sandbox_backend.as_deref()),
        "sandbox_url" => s(config.sandbox_url.as_deref()),
        "sandbox_api_key" => config.sandbox_api_key.as_ref().map(|_| Json::Null),
        "preset" => s(config.preset.as_deref()),
        "rhai_loop" | "providers" => None,
        _ => path.strip_prefix("features.").and_then(|feature| {
            b(config
                .features
                .as_ref()
                .and_then(|f| f.entries.get(feature))
                .copied())
        }),
    }
}

/// What the runtime resolves when a catalog key is unset — the value an
/// empty control *means*. Read off the same constructors the engine reads
/// (`SandboxRuntimeConfig::default()`, `LspConfig::default()`, …), never a
/// second copy of a literal; `Null` where the runtime has no opinion (the
/// key is genuinely unset: an api key, a base URL, a hook socket path).
/// Preset-governed keys are filled by the tier before this matters, so
/// they are not listed.
///
/// Known limitations: posture keys (`approval_policy`, `sandbox_mode`) and
/// `reasoning_effort` resolve per session / per provider, so they carry no
/// default here; the sandbox filesystem's `exclude_*` switches are the
/// backend's call (`Option<bool>` all the way down) and stay null.
fn runtime_default(path: &str) -> Json {
    let s = |v: String| Json::String(v);
    let n = |v: u64| Json::Number(v.into());
    match path {
        "turn_executor" => s(BUILTIN_TURN_EXECUTOR_ID.to_string()),
        "telemetry" => Json::Bool(Config::default().telemetry_enabled()),
        "desktop.enabled" => {
            // `resolve_desktop_launch` skips only on `Some(false)`.
            Json::Bool(true)
        }
        "compaction.strategy" => s(BUILTIN_COMPACTION_STRATEGY.to_string()),
        "snapshots.max_age_days" => n(SnapshotsConfig::default().max_age_days),
        "edit.parse_gate" => Json::Bool(EditConfig::default().parse_gate_enabled()),
        "skills.registry_url" => s(SkillsConfig::default().registry_url()),
        "skills.max_install_size_bytes" => n(SkillsConfig::default().max_install_size_bytes()),
        "lsp.enabled" => Json::Bool(crate::lsp::LspConfig::default().enabled),
        "lsp.include_warnings" => Json::Bool(crate::lsp::LspConfig::default().include_warnings),
        "lsp.poll_after_edit_ms" => n(crate::lsp::LspConfig::default().poll_after_edit_ms),
        "network.default" => s(NetworkPolicyToml::default().default),
        "sandbox.fail_if_unavailable" => {
            Json::Bool(SandboxRuntimeConfig::default().fail_if_unavailable)
        }
        "sandbox.prefer_bwrap" => Json::Bool(SandboxRuntimeConfig::default().prefer_bwrap),
        "sandbox.network.allow_managed_domains_only" => {
            Json::Bool(SandboxNetworkConfig::default().allow_managed_domains_only)
        }
        _ => Json::Null,
    }
}

fn selection_source(config: &Config, persisted: bool) -> &'static str {
    if config.preset.is_some() || config.mode.is_some() {
        "config"
    } else if persisted {
        "settings"
    } else {
        "default"
    }
}

/// Build the full snapshot: tiers, selection, per-key state, file tree,
/// over the available-models `model_catalog` the `model`-kind keys pick from.
pub fn snapshot(
    startup: &Config,
    workspace: &Path,
    config_path: &Path,
    model_catalog: &[codesmith_state::AvailableModel],
) -> anyhow::Result<PresetSnapshot> {
    snapshot_with(
        startup,
        config_path,
        &PresetCatalog::load(Some(workspace)),
        crate::presets::persisted_selection(),
        model_catalog,
    )
}

/// Testable core: [`snapshot`] against a caller-built catalog. `persisted`
/// is the preset the last `/preset` saved — passed in so tests never read
/// the developer's settings file.
fn snapshot_with(
    startup: &Config,
    config_path: &Path,
    preset_catalog: &PresetCatalog,
    persisted: Option<String>,
    model_catalog: &[codesmith_state::AvailableModel],
) -> anyhow::Result<PresetSnapshot> {
    let raw = read_config_or_empty(config_path)
        .map_err(|err| anyhow::anyhow!("read config.toml: {err}"))?;
    let mut doc: DocumentMut = raw
        .parse()
        .map_err(|err| anyhow::anyhow!("config.toml parse error: {err}"))?;
    // A model key under its former name alone presents under the current
    // one — what the loader reads it as, and what the next edit migrates.
    migrate_former_model_keys(&mut doc);
    // Selection prefers the *file* layer: after `selectPreset` the snapshot
    // must show what the next launch folds, not the stale running choice.
    let file_selection = doc_lookup_json(&doc, "preset")
        .and_then(|value| value.as_str().map(str::to_string))
        .or_else(|| {
            doc_lookup_json(&doc, "mode").and_then(|value| value.as_str().map(str::to_string))
        });
    let selection_raw = file_selection
        .clone()
        .or_else(|| startup.preset_selection().map(str::to_string))
        // The preset the last `/preset` persisted: the REPL folds it at
        // startup, and the page presents the same tier.
        .or_else(|| persisted.clone())
        .unwrap_or_else(|| "full".to_string());
    // What the name could not be resolved to is said here, never dropped:
    // the page highlights whatever `selected` ends up being.
    let mut warnings = Vec::new();
    let selection = match canonicalize_preset_name(&selection_raw) {
        Ok((name, None)) => name,
        Ok((name, Some(warning))) => {
            warnings.push(warning);
            name
        }
        Err(err) => {
            warnings.push(format!(
                "preset selection {selection_raw:?} was rejected ({err}); showing the default tier 'full'"
            ));
            "full".to_string()
        }
    };
    let loaded = match preset_catalog.get_ci(&selection).cloned() {
        Some(loaded) => loaded,
        None => {
            warnings.push(format!(
                "preset {selection:?} is not in the catalog; showing the default tier 'full'"
            ));
            preset_catalog
                .get_ci("full")
                .cloned()
                .expect("full is compiled in")
        }
    };
    // A selection naming the tier by a former name (`middle`) follows the
    // tier: said here, never dropped.
    warnings.extend(former_name_notice(&selection, &loaded.name));
    // An alias (`all`) has no card of its own: a selection of it presents
    // as its tier the same way, and says so — the file keeps the name,
    // which is the desktop entry.
    let presented = preset_catalog
        .alias_tier(&loaded.name)
        .unwrap_or(loaded.name.as_str())
        .to_string();
    if presented != loaded.name {
        warnings.push(format!(
            "preset name '{}' selects '{}' (the same switches); it has no tier of its own — \
             it is the name that opens the desktop UI in place of the terminal REPL",
            loaded.name, presented
        ));
    }

    // Present the launch-equivalent view: `codesmith serve` does not fold
    // the preset layer at startup (the REPL path does), so fold the
    // resolved tier into a clone here — the same rationale as `codesmith
    // doctor` folding "so the reported tier (and the effective switches)
    // match an interactive session". Idempotent for an already-folded
    // config: fill-if-unset finds the filled values and no-ops.
    let mut view = startup.clone();
    view.preset_deviated |= crate::presets::apply_to_config(&mut view, &loaded.definition);
    if view.preset.is_none() {
        view.preset = Some(presented.clone());
    }

    let tiers: Vec<TierView> = preset_catalog
        .iter()
        .map(|loaded| TierView {
            name: loaded.name.clone(),
            description: loaded.definition.description.clone().unwrap_or_default(),
            source: loaded.source.label().to_string(),
        })
        .collect();

    let mut keys = Vec::new();
    let mut deviated = Vec::new();
    // The presented view folds the file-selected tier; the running process
    // keeps its startup selection until the next launch. That divergence is
    // restart-pending exactly like a dial whose file value differs from the
    // running fold — the fold above makes `view.preset` equal the file
    // selection, so the per-key comparison below cannot see it on its own.
    // A tier that comes only from the persisted selection is not
    // restart-pending: `serve` folds nothing on launch for it to pick up.
    let startup_selection = startup
        .preset_selection()
        .map(str::to_string)
        .or_else(|| persisted.clone())
        .unwrap_or_else(|| "full".to_string());
    let startup_tier = canonicalize_preset_name(&startup_selection)
        .map(|(name, _)| name)
        .unwrap_or_else(|_| "full".to_string());
    // A former tier name follows its tier (`middle` → `full`), and an alias
    // resolves to its tier too (`all` → `full`), so both are compared by
    // what they resolve to: neither in the file is pending against a
    // process already on the tier's switches. Anything else compares as
    // written.
    let resolved = |name: &str| match preset_catalog.get_ci(name) {
        Some(loaded) => preset_catalog
            .alias_tier(&loaded.name)
            .unwrap_or(loaded.name.as_str())
            .to_string(),
        None => name.to_string(),
    };
    let mut restart_pending = resolved(&selection) != resolved(&startup_tier);
    for entry in catalog() {
        // File value stays unmasked for comparisons (source, deviation,
        // restart); display masking happens per-path in `file_tree` and via
        // the masked `value` below.
        let file_value = doc_lookup_json(&doc, entry.path);
        let file_raw_present = file_value.is_some();
        let baseline = definition_baseline(&loaded.definition, entry.path);
        // File-layer keys (output_mode / log_level) are not carried
        // by the folded Config — the file value *is* the effective one.
        let running = if NON_RUNTIME_KEYS.contains(&entry.path) {
            file_value.clone()
        } else {
            effective_value(&view, entry.path)
        };
        // The page edits the file for the next launch, so a file value is
        // what the control holds; the running fold's copy only feeds the
        // restart comparison below.
        let presented = file_value.clone().or_else(|| running.clone());
        let set = presented.is_some();
        let mut value = presented.unwrap_or(Json::Null);
        let source = if file_raw_present {
            KeySource::ExplicitFile
        } else if entry.preset_governed
            && baseline.is_some()
            && value == baseline.clone().unwrap_or(Json::Null)
        {
            KeySource::Baseline
        } else if set {
            KeySource::ExplicitOther
        } else {
            KeySource::Default
        };
        if entry.preset_governed && file_raw_present && baseline.is_some() && file_value != baseline
        {
            deviated.push(entry.path.to_string());
        }
        // The `preset` key compares by what each name resolves to: `middle`
        // in the file is the running `full` — nothing to pick up on restart.
        let same_preset = entry.path == "preset"
            && match (
                file_value.as_ref(),
                running.as_ref().and_then(|v| v.as_str()),
            ) {
                (Some(Json::String(file)), Some(running)) => resolved(file) == resolved(running),
                _ => false,
            };
        // Secrets compare as "always pending" against their masked value —
        // skip them; a secret change needs a restart either way and the
        // notice is already up after any edit batch. Whole-table rows are
        // read-only passthroughs: their presence in the file is not a
        // pending change.
        if file_raw_present
            && file_value.as_ref() != running.as_ref()
            && !same_preset
            && !matches!(entry.kind, KeyKind::Secret | KeyKind::Table)
        {
            restart_pending = true;
        }
        if matches!(entry.kind, KeyKind::Secret) {
            value = Json::Null;
        }
        let baselines = if entry.preset_governed {
            preset_catalog
                .iter()
                .filter_map(|tier| {
                    definition_baseline(&tier.definition, entry.path).map(|value| BaselineView {
                        tier: tier.name.clone(),
                        value,
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        let (kind, options) = match entry.kind {
            KeyKind::Enum { options } => ("enum", Some(options)),
            KeyKind::Bool => ("bool", None),
            KeyKind::String => ("string", None),
            KeyKind::Secret => ("secret", None),
            KeyKind::Int => ("int", None),
            KeyKind::StringList => ("string-list", None),
            KeyKind::StringMap => ("string-map", None),
            KeyKind::Model => ("model", None),
            KeyKind::Table => ("table", None),
        };
        keys.push(KeyStateView {
            path: entry.path.to_string(),
            group: entry.group,
            preset_governed: entry.preset_governed,
            read_only: entry.read_only,
            secret: matches!(entry.kind, KeyKind::Secret),
            kind,
            options,
            label_en: entry.label_en.to_string(),
            label_zh: entry.label_zh.to_string(),
            desc_en: entry.desc_en.to_string(),
            desc_zh: entry.desc_zh.to_string(),
            value,
            default: runtime_default(entry.path),
            set,
            source,
            baselines,
            resettable: matches!(source, KeySource::ExplicitFile)
                && !entry.read_only
                && !matches!(entry.kind, KeyKind::Table),
        });
    }

    let effective = if view.preset_deviated || !deviated.is_empty() {
        "diy".to_string()
    } else {
        presented.clone()
    };

    Ok(PresetSnapshot {
        tiers,
        selection: SelectionView {
            selected: presented.clone(),
            selected_source: if file_selection.is_some() {
                "config".to_string()
            } else {
                selection_source(startup, persisted.is_some()).to_string()
            },
            effective,
            deviated,
        },
        keys,
        model_catalog: model_catalog.iter().map(ModelCatalogView::from).collect(),
        file_tree: table_to_json(doc.as_table(), ""),
        restart_pending,
        warnings: preset_catalog
            .warnings
            .iter()
            .cloned()
            .chain(warnings)
            .collect(),
    })
}

// ---------------------------------------------------------------------------
// Apply
// ---------------------------------------------------------------------------

fn json_to_toml(value: &Json) -> Option<toml::Value> {
    match value {
        Json::Null => None,
        Json::Bool(b) => Some(toml::Value::Boolean(*b)),
        Json::Number(n) => n
            .as_i64()
            .map(toml::Value::Integer)
            .or_else(|| n.as_f64().map(toml::Value::Float)),
        Json::String(s) => Some(toml::Value::String(s.clone())),
        Json::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_to_toml(item)?);
            }
            Some(toml::Value::Array(out))
        }
        Json::Object(map) => {
            let mut table = toml::Table::new();
            for (key, val) in map {
                table.insert(key.clone(), json_to_toml(val)?);
            }
            Some(toml::Value::Table(table))
        }
    }
}

/// Type-check a JSON value against a catalog kind; `Err` carries the
/// human-readable reason.
fn check_kind(kind: KeyKind, value: &Json) -> Result<(), String> {
    let what = match (kind, value) {
        (KeyKind::Enum { options }, Json::String(s)) => {
            if options.contains(&s.as_str()) {
                return Ok(());
            }
            format!("value {s:?} not in [{}]", options.join(", "))
        }
        (KeyKind::Enum { .. }, _) => "expected a string".to_string(),
        (KeyKind::Bool, Json::Bool(_)) => return Ok(()),
        (KeyKind::Bool, _) => "expected a boolean".to_string(),
        // The catalog check is `check_model_value`'s; this is the type only.
        (KeyKind::String, Json::String(_))
        | (KeyKind::Secret, Json::String(_))
        | (KeyKind::Model, Json::String(_)) => return Ok(()),
        (KeyKind::String, _) | (KeyKind::Secret, _) | (KeyKind::Model, _) => {
            "expected a string".to_string()
        }
        (KeyKind::Int, Json::Number(n)) if n.is_i64() => return Ok(()),
        (KeyKind::Int, _) => "expected an integer".to_string(),
        (KeyKind::StringList, Json::Array(items)) => {
            if items.iter().all(|item| matches!(item, Json::String(_))) {
                return Ok(());
            }
            "expected an array of strings".to_string()
        }
        (KeyKind::StringList, _) => "expected an array of strings".to_string(),
        (KeyKind::StringMap, Json::Object(map)) => {
            if map.values().all(|v| matches!(v, Json::String(_))) {
                return Ok(());
            }
            "expected an object of strings".to_string()
        }
        (KeyKind::StringMap, _) => "expected an object of strings".to_string(),
        (KeyKind::Table, _) => return Err("table keys are read-only".to_string()),
    };
    Err(what)
}

/// Apply a batch of ops to the user's config.toml and return the fresh
/// snapshot (computed against the *running* fold, so `restartPending`
/// flips on the first edit). `catalog` is the available-models catalog the
/// `model`-kind writes are checked against ([`check_model_value`]).
pub fn apply(
    ops: &[PresetOp],
    startup: &Config,
    workspace: &Path,
    config_path: &Path,
    model_catalog: &[codesmith_state::AvailableModel],
) -> Result<PresetSnapshot, ApplyError> {
    let raw = read_config_or_empty(config_path)
        .map_err(|err| ApplyError::new("io", format!("read config.toml: {err}")))?;
    // A file naming a model key under both spellings is resolved before the
    // edit (current wins), so the persisted file drops the former one.
    let (raw, _) = codesmith_config::resolve_former_model_keys(&raw);
    let mut doc: DocumentMut = raw.parse().map_err(|err| {
        ApplyError::new("invalid_file", format!("config.toml parse error: {err}"))
    })?;
    // Compatibility migration: a model key still under its former name alone
    // is renamed to the current one before the ops run, so the ops (and the
    // page) address it by the name the loader writes; the write below
    // persists the migrated file.
    for note in migrate_former_model_keys(&mut doc) {
        tracing::info!(target: "codesmith::config", path = %config_path.display(), "{note}");
    }

    let preset_catalog = PresetCatalog::load(Some(workspace));
    for op in ops {
        match op {
            PresetOp::SelectPreset { name } => {
                let canonical = canonicalize_preset_name(name)
                    .map_err(|err| ApplyError::new("bad_preset", format!("{err}")))?
                    .0;
                let Some(loaded) = preset_catalog.get_ci(&canonical).cloned() else {
                    return Err(ApplyError::new(
                        "bad_preset",
                        format!(
                            "unknown preset {canonical:?}; available: {:?}",
                            preset_catalog.names()
                        ),
                    ));
                };
                // The resolved name is what gets written: a former tier
                // name (`middle`) follows its tier.
                doc_set(&mut doc, "preset", toml::Value::String(loaded.name.clone()))
                    .map_err(|err| ApplyError::new("bad_value", err))?;
                // The deprecated alias would keep outranking nothing but
                // dirties the file; consume it like the startup fold does.
                doc_unset(&mut doc, "mode").map_err(|err| ApplyError::new("bad_value", err))?;
            }
            PresetOp::Set { path, value } => {
                if value.is_null() {
                    // `set: null` reads as unset — keeps the UI single-op.
                    refuse_table_target(&doc, path)?;
                    doc_unset(&mut doc, path).map_err(|err| ApplyError::new("bad_value", err))?;
                    continue;
                }
                let entry = catalog().iter().find(|entry| entry.path == path.as_str());
                match entry {
                    Some(entry) if entry.read_only => {
                        return Err(ApplyError::new(
                            "read_only",
                            format!("{path:?} is read-only (owned by a dedicated editor)"),
                        ));
                    }
                    Some(entry) => {
                        check_kind(entry.kind, value).map_err(|reason| {
                            ApplyError::new("bad_value", format!("{path}: {reason}"))
                        })?;
                        if entry.kind == KeyKind::Model {
                            check_model_value(&mut doc, path, value, model_catalog)
                                .map_err(|reason| ApplyError::new("bad_value", reason))?;
                        }
                    }
                    None => {
                        // Not curated: only leaf values already present in
                        // the file may be edited (no conjuring new keys from
                        // the UI, no overwriting whole sections either).
                        if !doc_has(&doc, path) {
                            return Err(ApplyError::new(
                                "unknown_key",
                                format!(
                                    "{path:?} is not a known config key and is not present in config.toml"
                                ),
                            ));
                        }
                        refuse_table_target(&doc, path)?;
                    }
                }
                let toml_value = json_to_toml(value).ok_or_else(|| {
                    ApplyError::new("bad_value", format!("{path}: unsupported value"))
                })?;
                doc_set(&mut doc, path, toml_value)
                    .map_err(|err| ApplyError::new("bad_value", err))?;
            }
            PresetOp::Unset { path } => {
                if !doc_has(&doc, path) {
                    return Err(ApplyError::new(
                        "not_resettable",
                        format!("{path:?} is not set in config.toml"),
                    ));
                }
                // Whole tables — cataloged (`rhai_loop`, `providers`) or not
                // — are never unset: removing one drops every key under it.
                refuse_table_target(&doc, path)?;
                doc_unset(&mut doc, path).map_err(|err| ApplyError::new("bad_value", err))?;
            }
        }
    }

    // Whole-document validation: the file is never persisted in a state the
    // loader would reject.
    let rendered = doc.to_string();
    toml::from_str::<Config>(&rendered).map_err(|err| {
        ApplyError::new(
            "invalid_file",
            format!("edit would produce an invalid config.toml: {err}"),
        )
    })?;

    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| ApplyError::new("io", format!("create config dir: {err}")))?;
    }
    write_config_file_private(config_path, &rendered)
        .map_err(|err| ApplyError::new("io", format!("write config.toml: {err}")))?;

    snapshot(startup, workspace, config_path, model_catalog)
        .map_err(|err| ApplyError::new("io", format!("re-snapshot: {err}")))
}

/// The `model`-kind write rule over the available-models catalog: the value
/// must be a model id the catalog lists. `main_model` carries its row's
/// route — a row under a route other than the file's active one also writes
/// `provider` (a builtin slug) or `custom_provider` (a custom id); a
/// custom-to-builtin switch drops `custom_provider`, which would otherwise
/// keep outranking `provider`. The secondary (`subagents.worker_model`)
/// runs on the route the main model resolves to, so a row under another
/// route is refused rather than written dead. An id listed under several
/// routes resolves to the active route's row, else the first listed
/// (providers lexical, rows in stored order).
fn check_model_value(
    doc: &mut DocumentMut,
    path: &str,
    value: &Json,
    catalog: &[codesmith_state::AvailableModel],
) -> Result<(), String> {
    let Json::String(id) = value else {
        return Ok(());
    };
    let active = active_route_in(doc);
    let row = catalog
        .iter()
        .find(|row| row.model_id == *id && row.provider == active)
        .or_else(|| catalog.iter().find(|row| row.model_id == *id))
        .ok_or_else(|| {
            format!(
                "{path}: model {id:?} is not in the available-models catalog (catalog it on the Models page first)"
            )
        })?;
    match path {
        "main_model" if row.provider != active => {
            if builtin_route(&row.provider) {
                if doc_has(doc, "custom_provider") {
                    doc_unset(doc, "custom_provider")?;
                }
                doc_set(doc, "provider", toml::Value::String(row.provider.clone()))?;
            } else {
                doc_set(
                    doc,
                    "custom_provider",
                    toml::Value::String(row.provider.clone()),
                )?;
            }
            Ok(())
        }
        "subagents.worker_model" if row.provider != active => Err(format!(
            "{path}: model {id:?} is listed under route {:?}, but the active route is {active:?} — the secondary runs on the active route, so pick one of its models",
            row.provider
        )),
        _ => Ok(()),
    }
}

/// The route the file's next launch resolves to: its `custom_provider` when
/// set (it outranks `provider`), else its `provider`, else the loader's
/// default (`deepseek`).
fn active_route_in(doc: &DocumentMut) -> String {
    for key in ["custom_provider", "provider"] {
        if let Some(value) = doc.get(key).and_then(|item| item.as_str())
            && !value.trim().is_empty()
        {
            return value.trim().to_string();
        }
    }
    "deepseek".to_string()
}

/// Whether `route` is a builtin provider slug (an exact `ProviderKind`
/// spelling) rather than a `[[providers.custom]]` id.
fn builtin_route(route: &str) -> bool {
    codesmith_config::ProviderKind::ALL
        .iter()
        .any(|kind| kind.as_str() == route)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::apply_to_config;

    /// Built-ins only — tests must not read the developer's ~/.codesmith.
    fn builtin_catalog() -> PresetCatalog {
        PresetCatalog::load_from(None, None)
    }

    fn folded_startup() -> Config {
        let full = builtin_catalog()
            .get_ci("full")
            .cloned()
            .expect("full builtin");
        let mut config = Config::default();
        apply_to_config(&mut config, &full.definition);
        config.preset = Some(full.name.clone());
        config
    }

    fn temp_config(content: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, content).expect("write fixture");
        (dir, path)
    }

    fn key_state<'a>(snap: &'a PresetSnapshot, path: &str) -> &'a KeyStateView {
        snap.keys
            .iter()
            .find(|key| key.path == path)
            .unwrap_or_else(|| panic!("catalog row {path:?} missing"))
    }

    #[test]
    fn governed_keys_match_apply_to_config() {
        // The catalog's governed set must equal what the preset layer folds
        // (presets.rs) — and the fold is the oracle, not a second list. Two
        // definitions that disagree on every dial are folded onto default
        // configs: a catalog row differs between the two folds exactly when
        // the fold writes it. (Against an untouched config the comparison
        // would also count the keys of a section the fold materializes:
        // `network.allow` beside a preset's `network.audit`.)
        let unset = Config::default();
        let opposite = |path: &str, way: bool| {
            let current = effective_value(&unset, path)
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            if way { !current } else { current }
        };
        let other = |path: &str, way: bool| match effective_value(&unset, path) {
            Some(Json::String(current)) => {
                format!("{current}-{}", if way { "x" } else { "y" })
            }
            _ => (if way { "x" } else { "y" }).to_string(),
        };
        let fold_all = |way: bool| {
            let bool_of = |path: &str| Some(opposite(path, way));
            let str_of = |path: &str| Some(other(path, way));
            let mut folded = Config::default();
            let deviated = apply_to_config(
                &mut folded,
                &PresetDefinitionToml {
                    provider: str_of("provider"),
                    reasoning_effort: str_of("reasoning_effort"),
                    approval_policy: str_of("approval_policy"),
                    sandbox_mode: str_of("sandbox_mode"),
                    max_subagents: Some(if way { 7 } else { 5 }),
                    // The preset's primary overrides the main loop at launch
                    // (main_root), not through `apply_to_config`; two
                    // distinct ids keep the tiers' baselines apart.
                    model: Some(if way {
                        "x".to_string()
                    } else {
                        "y".to_string()
                    }),
                    subagent_model: str_of("subagents.worker_model"),
                    tools_progressive_disclosure: bool_of("tools.progressive_disclosure"),
                    features: Some(
                        FEATURE_KEYS
                            .iter()
                            .map(|key| (key.to_string(), opposite(&format!("features.{key}"), way)))
                            .collect(),
                    ),
                    index_enabled: bool_of("index.enabled"),
                    lsp_enabled: bool_of("lsp.enabled"),
                    lsp_include_warnings: bool_of("lsp.include_warnings"),
                    snapshots_enabled: bool_of("snapshots.enabled"),
                    sandbox_enabled: bool_of("sandbox.enabled"),
                    memory_enabled: bool_of("memory.enabled"),
                    memory_kod_enabled: bool_of("memory.kod_enabled"),
                    context_enabled: bool_of("context.enabled"),
                    context_project_pack: bool_of("context.project_pack"),
                    capacity_enabled: bool_of("capacity.enabled"),
                    auto_cost_saving: bool_of("auto.cost_saving"),
                    network_audit: bool_of("network.audit"),
                    strict_tool_mode: bool_of("strict_tool_mode"),
                    ..Default::default()
                },
            );
            // Nothing was set before the fold, so nothing can have deviated.
            assert!(!deviated);
            folded
        };
        let heads = fold_all(true);
        let tails = fold_all(false);

        let governed: Vec<&str> = catalog()
            .iter()
            .filter(|entry| entry.preset_governed)
            .map(|entry| entry.path)
            .collect();
        let folded_paths: Vec<&str> = catalog()
            .iter()
            .filter(|entry| {
                effective_value(&heads, entry.path) != effective_value(&tails, entry.path)
            })
            .map(|entry| entry.path)
            .collect();
        assert_eq!(governed, folded_paths);
    }

    #[test]
    fn two_model_preset_presents_its_subagent_baselines() {
        // A preset naming both models: the secondary's catalog row presents
        // the fold's value, and the tier's baseline is what a file value is
        // compared against. The deliberating roles have no row: they inherit
        // the primary by rule.
        let split = PresetDefinitionToml {
            model: Some("deepseek-v4-pro".to_string()),
            subagent_model: Some("deepseek-v4-flash".to_string()),
            ..PresetDefinitionToml::default()
        };
        let mut folded = Config::default();
        apply_to_config(&mut folded, &split);
        let paths = [("subagents.worker_model", "deepseek-v4-flash")];
        for (path, model) in paths {
            let expected = Some(Json::String(model.to_string()));
            assert_eq!(effective_value(&folded, path), expected, "{path}");
            assert_eq!(definition_baseline(&split, path), expected, "{path}");
        }
        // The built-in tiers name neither model: nothing to deviate from.
        for tier in builtin_catalog().iter() {
            for (path, _) in paths {
                assert_eq!(
                    definition_baseline(&tier.definition, path),
                    None,
                    "{}: {path}",
                    tier.name
                );
            }
        }
    }

    #[test]
    fn catalog_accessors_spot_check() {
        // The accessor match is compile-time exhaustive; spot-check that a
        // folded config surfaces values for representative keys per group.
        let startup = folded_startup();
        assert_eq!(
            effective_value(&startup, "index.enabled"),
            Some(Json::Bool(true))
        );
        assert_eq!(
            effective_value(&startup, "tools.progressive_disclosure"),
            Some(Json::Bool(true))
        );
        assert_eq!(
            effective_value(&startup, "max_subagents"),
            Some(Json::Number(32u64.into()))
        );
        // A key the tier leaves unset resolves to None (default), not panic.
        assert_eq!(effective_value(&startup, "api_key"), None);
    }

    /// The `default` column is only as good as its sources: each arm must
    /// equal what the engine's own constructor resolves, so a default that
    /// moves in the engine moves here or fails this test.
    #[test]
    fn runtime_defaults_are_read_off_the_engines_own_constructors() {
        let lsp = crate::lsp::LspConfig::default();
        let sandbox = SandboxRuntimeConfig::default();
        let skills = SkillsConfig::default();
        for (path, expected) in [
            (
                "turn_executor",
                Json::String(BUILTIN_TURN_EXECUTOR_ID.to_string()),
            ),
            (
                "compaction.strategy",
                Json::String(BUILTIN_COMPACTION_STRATEGY.to_string()),
            ),
            (
                "telemetry",
                Json::Bool(Config::default().telemetry_enabled()),
            ),
            (
                "snapshots.max_age_days",
                Json::Number(SnapshotsConfig::default().max_age_days.into()),
            ),
            (
                "edit.parse_gate",
                Json::Bool(EditConfig::default().parse_gate_enabled()),
            ),
            ("skills.registry_url", Json::String(skills.registry_url())),
            (
                "skills.max_install_size_bytes",
                Json::Number(skills.max_install_size_bytes().into()),
            ),
            ("lsp.enabled", Json::Bool(lsp.enabled)),
            ("lsp.include_warnings", Json::Bool(lsp.include_warnings)),
            (
                "lsp.poll_after_edit_ms",
                Json::Number(lsp.poll_after_edit_ms.into()),
            ),
            (
                "network.default",
                Json::String(NetworkPolicyToml::default().default),
            ),
            (
                "sandbox.fail_if_unavailable",
                Json::Bool(sandbox.fail_if_unavailable),
            ),
            ("sandbox.prefer_bwrap", Json::Bool(sandbox.prefer_bwrap)),
            (
                "sandbox.network.allow_managed_domains_only",
                Json::Bool(SandboxNetworkConfig::default().allow_managed_domains_only),
            ),
        ] {
            assert_eq!(runtime_default(path), expected, "{path}");
        }
        // Keys the runtime has no opinion on stay null — the page says
        // "unset", never a made-up value.
        for path in [
            "base_url",
            "api_key",
            "sandbox_url",
            "approval_policy",
            "sandbox_mode",
        ] {
            assert_eq!(runtime_default(path), Json::Null, "{path}");
        }
    }

    /// An unset dial presents the runtime default beside a null `value`:
    /// the control stays empty (unset), the page can show what that means.
    /// A set key's `value` is untouched by its default.
    #[test]
    fn an_unset_key_presents_its_runtime_default_without_becoming_a_value() {
        let (_dir, path) = temp_config("");
        let startup = Config::default();
        let snap = snapshot_with(&startup, &path, &builtin_catalog(), None, &[]).expect("snapshot");
        let poll = key_state(&snap, "lsp.poll_after_edit_ms");
        assert_eq!(poll.value, Json::Null);
        assert!(!poll.set);
        assert_eq!(poll.source, KeySource::Default);
        assert_eq!(poll.default, Json::Number(5000u64.into()));
        // Set through the file: the file value is the value; the default
        // rides along untouched, never spliced into the control.
        let (_dir, path) = temp_config("[lsp]\npoll_after_edit_ms = 250\n");
        let snap = snapshot_with(&startup, &path, &builtin_catalog(), None, &[]).expect("snapshot");
        let poll = key_state(&snap, "lsp.poll_after_edit_ms");
        assert_eq!(poll.value, Json::Number(250u64.into()));
        assert_eq!(poll.default, Json::Number(5000u64.into()));
        // A key with no runtime default presents null on both columns.
        let base = key_state(&snap, "base_url");
        assert_eq!(
            (base.value.clone(), base.default.clone()),
            (Json::Null, Json::Null)
        );
    }

    #[test]
    fn serve_style_unfolded_config_presents_launch_equivalent_view() {
        // `codesmith serve` (the desktop backend) never folds the preset
        // layer; the snapshot must still present what a launch folds.
        let (_dir, path) = temp_config("");
        let startup = Config::default();
        let snap = snapshot_with(&startup, &path, &builtin_catalog(), None, &[]).expect("snapshot");
        let index = key_state(&snap, "index.enabled");
        assert_eq!(index.value, Json::Bool(true));
        assert_eq!(index.source, KeySource::Baseline);
        assert_eq!(snap.selection.effective, "full");
        assert!(!snap.restart_pending, "the startup tier is what runs");
    }

    #[test]
    fn former_name_middle_presents_full_and_is_not_restart_pending() {
        // A config written before the 2026-12-07 rename still names
        // `middle`: the page presents `full` under its own name, says why,
        // and does not flag a restart against a process already on `full`.
        let (_dir, path) = temp_config("preset = \"middle\"\n");
        let startup = folded_startup();
        let snap = snapshot_with(&startup, &path, &builtin_catalog(), None, &[]).expect("snapshot");
        assert_eq!(snap.selection.selected, "full");
        assert_eq!(snap.selection.effective, "full");
        assert!(!snap.restart_pending);
        assert!(
            snap.warnings
                .iter()
                .any(|warning| warning.contains("'middle'") && warning.contains("'full'")),
            "{:?}",
            snap.warnings
        );
    }

    #[test]
    fn alias_all_presents_full_and_is_not_restart_pending() {
        // `preset = "all"` is the desktop entry on `full`'s switches. The
        // alias has no card of its own: the page presents `full`, says why,
        // and a process already on `full` has nothing to pick up.
        let (_dir, path) = temp_config("preset = \"all\"\n");
        let snap = snapshot_with(&Config::default(), &path, &builtin_catalog(), None, &[])
            .expect("snapshot");
        assert_eq!(snap.selection.selected, "full");
        assert_eq!(snap.selection.selected_source, "config");
        assert_eq!(snap.selection.effective, "full");
        assert!(!snap.restart_pending);
        assert!(
            snap.warnings
                .iter()
                .any(|warning| warning.contains("'all' selects 'full'")),
            "{:?}",
            snap.warnings
        );
        // No card and no baseline column of its own: every column is a
        // listed tier.
        let listed: Vec<&str> = snap.tiers.iter().map(|tier| tier.name.as_str()).collect();
        assert_eq!(listed, ["simple", "full", "experiment"]);
        for key in &snap.keys {
            for baseline in &key.baselines {
                assert!(
                    listed.contains(&baseline.tier.as_str()),
                    "{}",
                    baseline.tier
                );
            }
        }
    }

    #[test]
    fn tier_switch_from_running_selection_is_restart_pending() {
        // The presented view folds the file-selected tier, but the running
        // serve process keeps its startup selection until the next launch —
        // a differing tier is restart-pending like any deviating dial,
        // re-selecting the startup tier is not.
        let (_dir, path) = temp_config("preset = \"simple\"\n");
        let snap = snapshot_with(&Config::default(), &path, &builtin_catalog(), None, &[])
            .expect("snapshot");
        assert!(snap.restart_pending, "simple selected while running full");
        std::fs::write(&path, "preset = \"full\"\n").expect("rewrite fixture");
        let snap = snapshot_with(&Config::default(), &path, &builtin_catalog(), None, &[])
            .expect("snapshot");
        assert!(!snap.restart_pending, "the startup tier re-selected");
    }

    #[test]
    fn source_resolution_and_deviation() {
        let (_dir, path) =
            temp_config("# my comment\nstrict_tool_mode = true\n\n[mystery]\nkeep = \"me\"\n");
        let startup = folded_startup();
        let snap = snapshot_with(&startup, &path, &builtin_catalog(), None, &[]).expect("snapshot");

        // File-present governed key that disagrees with full's baseline:
        // explicit-file, resettable, and reports diy.
        let strict = key_state(&snap, "strict_tool_mode");
        assert_eq!(strict.source, KeySource::ExplicitFile);
        assert!(strict.resettable);
        assert!(
            snap.selection
                .deviated
                .contains(&"strict_tool_mode".to_string())
        );
        assert_eq!(snap.selection.effective, "diy");

        // Unset governed key that the tier filled: baseline, not resettable.
        let index = key_state(&snap, "index.enabled");
        assert_eq!(index.source, KeySource::Baseline);
        assert!(!index.resettable);
        assert_eq!(index.value, Json::Bool(true));

        // restartPending: file true vs running fold false.
        assert!(snap.restart_pending);

        // Unknown keys stay visible in the file tree.
        let tree = snap.file_tree.get("mystery").and_then(|v| v.get("keep"));
        assert_eq!(tree, Some(&Json::String("me".to_string())));
    }

    #[test]
    fn explicit_other_from_env_like_override() {
        // No file entry, but the running fold has a value the tier did not
        // provide (env / CLI flag shaped): explicit-other, not resettable,
        // and the effective tier reports diy via preset_deviated.
        let (_dir, path) = temp_config("");
        let full = builtin_catalog()
            .get_ci("full")
            .cloned()
            .expect("full builtin");
        let mut startup = Config {
            max_subagents: Some(42),
            ..Config::default()
        };
        // `fold()` (apply_config_preset) is what ORs preset_deviated; emulate
        // it here since the test folds the definition directly.
        startup.preset_deviated |= apply_to_config(&mut startup, &full.definition);
        startup.preset = Some(full.name.clone());
        let snap = snapshot_with(&startup, &path, &builtin_catalog(), None, &[]).expect("snapshot");
        let dial = key_state(&snap, "max_subagents");
        assert_eq!(dial.source, KeySource::ExplicitOther);
        assert!(!dial.resettable);
        assert_eq!(snap.selection.effective, "diy");
    }

    #[test]
    fn secrets_are_masked_everywhere() {
        let (_dir, path) = temp_config("api_key = \"sk-secret\"\n");
        let mut startup = folded_startup();
        startup.api_key = Some("sk-secret".to_string());
        let snap = snapshot_with(&startup, &path, &builtin_catalog(), None, &[]).expect("snapshot");
        let key = key_state(&snap, "api_key");
        assert!(key.secret);
        assert_eq!(key.value, Json::Null);
        assert!(key.set);
        assert_eq!(
            snap.file_tree.get("api_key"),
            Some(&Json::String("•••".to_string()))
        );
    }

    /// Found in the review: only `api_key` paths masked, so `http_headers` —
    /// whose values carry `Authorization: Bearer …` — was served in clear by
    /// the preset snapshot and the file tree.
    #[test]
    fn http_header_values_are_masked_in_snapshot_and_file_tree() {
        let (_dir, path) =
            temp_config("api_key = \"sk-x\"\n[http_headers]\nAuthorization = \"Bearer s3cret\"\n");
        let mut startup = folded_startup();
        startup.api_key = Some("sk-x".to_string());
        startup.http_headers = Some(std::collections::HashMap::from([(
            "Authorization".to_string(),
            "Bearer s3cret".to_string(),
        )]));
        let snap = snapshot_with(&startup, &path, &builtin_catalog(), None, &[]).expect("snapshot");
        let headers = key_state(&snap, "http_headers");
        assert_eq!(
            headers.value["Authorization"],
            Json::String("•••".to_string()),
            "the snapshot masks header values"
        );
        assert_eq!(
            snap.file_tree["http_headers"]["Authorization"],
            Json::String("•••".to_string()),
            "the file tree masks header values"
        );
        assert!(
            !snap.file_tree.to_string().contains("s3cret"),
            "{}",
            snap.file_tree
        );
    }

    #[test]
    fn provider_api_keys_are_masked_in_the_file_tree() {
        // Credentials live at `providers.<id>.api_key` and inside
        // `[[providers.custom]]` entries — every leaf named `api_key` must
        // mask in the served file tree, not just the root slot.
        let (_dir, path) = temp_config(
            "[providers.openai]\napi_key = \"sk-live\"\nbase_url = \"https://x\"\n\n\
             [[providers.custom]]\nid = \"mine\"\napi_key = \"sk-custom\"\n",
        );
        let startup = folded_startup();
        let snap = snapshot_with(&startup, &path, &builtin_catalog(), None, &[]).expect("snapshot");
        assert_eq!(
            snap.file_tree.pointer("/providers/openai/api_key"),
            Some(&Json::String("•••".to_string()))
        );
        assert_eq!(
            snap.file_tree.pointer("/providers/custom/0/api_key"),
            Some(&Json::String("•••".to_string()))
        );
        // Non-secret neighbors stay readable.
        assert_eq!(
            snap.file_tree.pointer("/providers/openai/base_url"),
            Some(&Json::String("https://x".to_string()))
        );
    }

    /// A provider written as an inline table is the same data as
    /// `[providers.openai]`; its credential must mask the same way, and so
    /// must a secret nested in an array.
    #[test]
    fn inline_table_api_keys_are_masked_in_the_file_tree() {
        let (_dir, path) = temp_config(
            "providers.openai = { base_url = \"https://x\", api_key = \"sk-live\" }\n\
             tokens = [\"a\", { api_key = \"sk-nested\", label = \"n\" }]\n",
        );
        let snap = snapshot_with(&folded_startup(), &path, &builtin_catalog(), None, &[])
            .expect("snapshot");
        assert_eq!(
            snap.file_tree.pointer("/providers/openai/api_key"),
            Some(&Json::String("•••".to_string()))
        );
        assert_eq!(
            snap.file_tree.pointer("/providers/openai/base_url"),
            Some(&Json::String("https://x".to_string()))
        );
        assert_eq!(
            snap.file_tree.pointer("/tokens/1/api_key"),
            Some(&Json::String("•••".to_string()))
        );
        assert_eq!(
            snap.file_tree.pointer("/tokens/1/label"),
            Some(&Json::String("n".to_string()))
        );
    }

    /// `hook_sinks.unix_socket_path` lives only in config.toml (the
    /// app-server reads it from `ConfigToml`): its snapshot value is the
    /// file's, and setting it is not restart-pending against nothing.
    #[test]
    fn file_layer_hook_socket_path_reads_from_the_file() {
        let (_dir, path) = temp_config("[hook_sinks]\nunix_socket_path = \"/tmp/hooks.sock\"\n");
        let snap = snapshot_with(&Config::default(), &path, &builtin_catalog(), None, &[])
            .expect("snapshot");
        assert_eq!(
            key_state(&snap, "hook_sinks.unix_socket_path").value,
            Json::String("/tmp/hooks.sock".to_string())
        );
        assert!(
            !snap.restart_pending,
            "nothing is pending for the process to pick up"
        );
    }

    /// A `preset` the catalog cannot resolve is said, not silently shown as
    /// `full`; a deprecated alias keeps its warning.
    #[test]
    fn unresolved_preset_selection_is_warned_about() {
        let (_dir, path) = temp_config("preset = \"nope\"\n");
        let snap = snapshot_with(&Config::default(), &path, &builtin_catalog(), None, &[])
            .expect("snapshot");
        assert_eq!(snap.selection.selected, "full");
        assert!(
            snap.warnings.iter().any(|warning| warning.contains("nope")),
            "{:?}",
            snap.warnings
        );
        assert!(
            !snap
                .warnings
                .iter()
                .any(|warning| warning.contains("former name")),
            "an unknown selection is not a former name: {:?}",
            snap.warnings
        );

        std::fs::write(&path, "preset = \"balanced\"\n").expect("rewrite fixture");
        let snap = snapshot_with(&Config::default(), &path, &builtin_catalog(), None, &[])
            .expect("snapshot");
        assert!(
            snap.warnings
                .iter()
                .any(|warning| warning.contains("deprecated")),
            "{:?}",
            snap.warnings
        );
    }

    /// The tier the REPL's `/preset` persisted is the selection when neither
    /// the file nor the CLI chose one — the documented precedence — and it is
    /// not restart-pending; the file still wins over it.
    #[test]
    fn persisted_selection_is_the_selection_when_the_file_has_none() {
        let (_dir, path) = temp_config("");
        let snap = snapshot_with(
            &Config::default(),
            &path,
            &builtin_catalog(),
            Some("simple".to_string()),
            &[],
        )
        .expect("snapshot");
        assert_eq!(snap.selection.selected, "simple");
        assert_eq!(snap.selection.selected_source, "settings");
        assert!(!snap.restart_pending);

        std::fs::write(&path, "preset = \"all\"\n").expect("rewrite fixture");
        let snap = snapshot_with(
            &Config::default(),
            &path,
            &builtin_catalog(),
            Some("simple".to_string()),
            &[],
        )
        .expect("snapshot");
        // The file wins over the persisted selection; the alias presents as
        // its tier (see `alias_all_presents_full_and_is_not_restart_pending`).
        assert_eq!(snap.selection.selected, "full");
        assert_eq!(snap.selection.selected_source, "config");
    }

    /// A `model`-kind write is strict: the value must be a cataloged model
    /// id, `main_model` carries its row's route (a custom row sets
    /// `custom_provider`; a builtin row sets `provider` and drops
    /// `custom_provider`), and the secondary must belong to the active route.
    #[test]
    fn model_keys_pick_from_the_catalog_and_carry_their_route() {
        let (_dir, path) = temp_config("provider = \"deepseek\"\n");
        let startup = folded_startup();
        let ws = Path::new("/nonexistent-workspace");
        let row = |provider: &str, model_id: &str| codesmith_state::AvailableModel {
            provider: provider.to_string(),
            model_id: model_id.to_string(),
            display_name: None,
            context_window: None,
            vision: false,
            position: 0,
            updated_at: 0,
        };
        let catalog = [
            row("deepseek", "deepseek-v4-pro"),
            row("openai", "gpt-5"),
            row("mine", "mine-1"),
        ];
        let set = |path: &str, value: &str| PresetOp::Set {
            path: path.to_string(),
            value: Json::String(value.to_string()),
        };
        let text = || std::fs::read_to_string(&path).unwrap();

        // Not cataloged: refused, file untouched.
        let err = apply(
            &[set("main_model", "gpt-4o")],
            &startup,
            ws,
            &path,
            &catalog,
        )
        .unwrap_err();
        assert_eq!(err.code, "bad_value");
        assert!(err.message.contains("gpt-4o"), "{}", err.message);
        assert_eq!(text(), "provider = \"deepseek\"\n");

        // The snapshot lists the catalog and marks the keys.
        let snap = snapshot_with(&startup, &path, &builtin_catalog(), None, &catalog).unwrap();
        assert_eq!(key_state(&snap, "main_model").kind, "model");
        assert_eq!(key_state(&snap, "subagents.worker_model").kind, "model");
        assert_eq!(
            snap.model_catalog
                .iter()
                .map(|row| (row.provider.as_str(), row.model_id.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("deepseek", "deepseek-v4-pro"),
                ("openai", "gpt-5"),
                ("mine", "mine-1")
            ]
        );

        // The active route's row: written alone.
        apply(
            &[set("main_model", "deepseek-v4-pro")],
            &startup,
            ws,
            &path,
            &catalog,
        )
        .unwrap();
        assert!(
            text().contains("main_model = \"deepseek-v4-pro\""),
            "{}",
            text()
        );
        assert!(!text().contains("custom_provider"), "{}", text());

        // A custom route's row: the selection switches the route.
        apply(
            &[set("main_model", "mine-1")],
            &startup,
            ws,
            &path,
            &catalog,
        )
        .unwrap();
        assert!(text().contains("custom_provider = \"mine\""), "{}", text());

        // A builtin row from a custom route: `custom_provider` goes, so
        // `provider` is what the launch reads.
        apply(&[set("main_model", "gpt-5")], &startup, ws, &path, &catalog).unwrap();
        assert!(text().contains("provider = \"openai\""), "{}", text());
        assert!(!text().contains("custom_provider"), "{}", text());

        // The secondary must be served by the active route.
        let err = apply(
            &[set("subagents.worker_model", "deepseek-v4-pro")],
            &startup,
            ws,
            &path,
            &catalog,
        )
        .unwrap_err();
        assert!(err.message.contains("openai"), "{}", err.message);
        apply(
            &[set("subagents.worker_model", "gpt-5")],
            &startup,
            ws,
            &path,
            &catalog,
        )
        .unwrap();
    }

    /// A model key under its former spelling alone (`default_text_model`,
    /// `[subagents] default_model`) reads through the serde alias — until
    /// an edit writes the current name beside it and serde refuses the pair
    /// as a duplicate field. Every edit first migrates the file — the former
    /// name renamed in place, value and comment kept, whichever key the
    /// edit touches — and the page presents the key as the file's own.
    #[test]
    fn an_edit_migrates_a_model_key_s_former_name() {
        let startup = folded_startup();
        let ws = Path::new("/nonexistent-workspace");
        let catalog = [codesmith_state::AvailableModel {
            provider: "deepseek".to_string(),
            model_id: "deepseek-v4-flash".to_string(),
            display_name: None,
            context_window: None,
            vision: false,
            position: 0,
            updated_at: 0,
        }];
        let set = |path: &str, value: &str| PresetOp::Set {
            path: path.to_string(),
            value: Json::String(value.to_string()),
        };
        let former_only = || {
            temp_config(
                "auth_mode = \"api_key\"\n\
                 # Main model\ndefault_text_model = \"deepseek-v4-pro\"\n\
                 provider = \"deepseek\"\n\
                 [subagents]\ndefault_model = \"deepseek-v4-flash\"\n",
            )
        };

        // Before any edit the page presents the key as the file's own —
        // what the loader reads it as — so it is resettable.
        let (_dir, path) = former_only();
        let snap = snapshot_with(&startup, &path, &builtin_catalog(), None, &catalog).unwrap();
        let key = key_state(&snap, "main_model");
        assert_eq!(key.source, KeySource::ExplicitFile);
        assert!(key.resettable);
        assert_eq!(key.value, Json::String("deepseek-v4-pro".into()));

        // An edit touching neither model key still migrates both, in place:
        // the comment above the key travels with it.
        let (_dir, path) = former_only();
        apply(&[set("log_level", "debug")], &startup, ws, &path, &catalog).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("auth_mode = \"api_key\"\n"), "{text}");
        assert!(
            text.contains("# Main model\nmain_model = \"deepseek-v4-pro\"\n"),
            "{text}"
        );
        assert!(
            text.contains("worker_model = \"deepseek-v4-flash\"\n"),
            "{text}"
        );
        assert!(text.contains("log_level = \"debug\""), "{text}");
        assert!(!text.contains("default_text_model"), "{text}");
        assert!(!text.contains("default_model"), "{text}");

        // The reported edit: the main model changes under the current name.
        let (_dir, path) = former_only();
        apply(
            &[set("main_model", "deepseek-v4-flash")],
            &startup,
            ws,
            &path,
            &catalog,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# Main model\nmain_model = \"deepseek-v4-flash\"\n"),
            "{text}"
        );
        assert!(!text.contains("default_text_model"), "{text}");
        let config: Config = toml::from_str(&text).unwrap();
        assert_eq!(config.main_model.as_deref(), Some("deepseek-v4-flash"));

        // Reset finds the key under the current name too.
        let (_dir, path) = former_only();
        apply(
            &[PresetOp::Unset {
                path: "main_model".to_string(),
            }],
            &startup,
            ws,
            &path,
            &catalog,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("main_model"), "{text}");
        assert!(!text.contains("default_text_model"), "{text}");
        assert!(
            text.contains("worker_model = \"deepseek-v4-flash\"\n"),
            "{text}"
        );
    }

    #[test]
    fn unreadable_config_fails_loud_not_as_empty() {
        // A directory at the config path reads as an IO error, not NotFound:
        // snapshot must fail rather than present a phantom empty file, and
        // apply must refuse rather than write ops applied to that phantom
        // back over the real path.
        let dir = tempfile::tempdir().expect("tempdir");
        let bogus = dir.path().join("config.toml");
        std::fs::create_dir_all(&bogus).expect("make dir at config path");
        let startup = folded_startup();
        assert!(snapshot_with(&startup, &bogus, &builtin_catalog(), None, &[]).is_err());
        let err = apply(
            &[PresetOp::Set {
                path: "model".to_string(),
                value: Json::String("x".to_string()),
            }],
            &startup,
            Path::new("/nonexistent-workspace"),
            &bogus,
            &[],
        )
        .unwrap_err();
        assert_eq!(err.code, "io");
    }

    #[test]
    fn whole_table_targets_are_refused_not_destroyed() {
        // Set/unset on a table path — cataloged or not, null-set included —
        // must refuse rather than overwrite/drop every key under the
        // section.
        let (_dir, path) = temp_config("[network]\nallow = [\"a\"]\ndeny = [\"b\"]\n");
        let startup = folded_startup();
        let ws = Path::new("/nonexistent-workspace");
        let before = std::fs::read_to_string(&path).expect("read");

        let set_table = apply(
            &[PresetOp::Set {
                path: "network".to_string(),
                value: Json::Bool(true),
            }],
            &startup,
            ws,
            &path,
            &[],
        )
        .unwrap_err();
        assert_eq!(set_table.code, "read_only");

        let null_set_table = apply(
            &[PresetOp::Set {
                path: "network".to_string(),
                value: Json::Null,
            }],
            &startup,
            ws,
            &path,
            &[],
        )
        .unwrap_err();
        assert_eq!(null_set_table.code, "read_only");

        let unset_table = apply(
            &[PresetOp::Unset {
                path: "network".to_string(),
            }],
            &startup,
            ws,
            &path,
            &[],
        )
        .unwrap_err();
        assert_eq!(unset_table.code, "read_only");

        // Cataloged table unset keeps refusing through the same shape check.
        let (_d2, p2) = temp_config("[rhai_loop]\nheartbeat_s = 1\n");
        let err = apply(
            &[PresetOp::Unset {
                path: "rhai_loop".to_string(),
            }],
            &startup,
            ws,
            &p2,
            &[],
        )
        .unwrap_err();
        assert_eq!(err.code, "read_only");

        // An array-of-tables target is a whole table too: this is the one
        // shape the old leaf-only walk did see, so an unset here really
        // would have dropped every [[providers.custom]] entry.
        let (_d3, p3) = temp_config(
            "[providers.openai]\napi_key = \"sk\"\n\n[[providers.custom]]\nid = \"mine\"\n",
        );
        let err = apply(
            &[PresetOp::Unset {
                path: "providers.custom".to_string(),
            }],
            &startup,
            ws,
            &p3,
            &[],
        )
        .unwrap_err();
        assert_eq!(err.code, "read_only");
        let after = std::fs::read_to_string(&p3).expect("read back");
        assert!(after.contains("[[providers.custom]]"), "{after}");

        // Rejected batches leave the file untouched.
        assert_eq!(std::fs::read_to_string(&path).expect("read"), before);
    }

    #[test]
    fn apply_set_updates_file_and_preserves_comments() {
        let (_dir, path) = temp_config("# keep\nmodel = \"deepseek-chat\"\n");
        let startup = folded_startup();
        let snap = apply(
            &[PresetOp::Set {
                path: "memory.enabled".to_string(),
                value: Json::Bool(false),
            }],
            &startup,
            Path::new("/nonexistent-workspace"),
            &path,
            &[],
        )
        .expect("apply");
        let text = std::fs::read_to_string(&path).expect("read back");
        assert!(text.contains("# keep"));
        assert!(text.contains("[memory]"));
        assert!(text.contains("enabled = false"));
        // The control holds the file value (the next launch's); the *running*
        // fold still has the old one — exactly what restartPending reports.
        let memory = key_state(&snap, "memory.enabled");
        assert_eq!(memory.value, Json::Bool(false));
        assert_eq!(memory.source, KeySource::ExplicitFile);
        assert_eq!(
            snap.file_tree.pointer("/memory/enabled"),
            Some(&Json::Bool(false))
        );
        assert!(snap.restart_pending);
    }

    #[test]
    fn apply_set_presents_the_file_value_so_the_control_holds_the_choice() {
        // A startup fold on `high` (what the serve process launched with):
        // choosing `low` writes the file, and the fresh snapshot must present
        // `low`. Presenting the running `high` made the segmented control snap
        // back on every click — no tier but the startup one could be selected.
        let (_dir, path) = temp_config("reasoning_effort = \"high\"\n");
        let startup = Config {
            reasoning_effort: Some("high".to_string()),
            ..Config::default()
        };
        let snap = apply(
            &[PresetOp::Set {
                path: "reasoning_effort".to_string(),
                value: Json::String("low".to_string()),
            }],
            &startup,
            Path::new("/nonexistent-workspace"),
            &path,
            &[],
        )
        .expect("apply");
        let key = key_state(&snap, "reasoning_effort");
        assert_eq!(key.value, Json::String("low".to_string()));
        assert_eq!(key.source, KeySource::ExplicitFile);
        assert!(key.resettable);
        // The running process still folds `high` until restart: said here.
        assert!(snap.restart_pending);
        assert!(
            std::fs::read_to_string(&path)
                .expect("read back")
                .contains("reasoning_effort = \"low\"")
        );
    }

    #[test]
    fn apply_rejects_bad_ops() {
        let (_dir, path) = temp_config("model = \"deepseek-chat\"\n");
        let startup = folded_startup();
        let ws = Path::new("/nonexistent-workspace");

        let unknown = apply(
            &[PresetOp::Set {
                path: "totally.made_up".to_string(),
                value: Json::Bool(true),
            }],
            &startup,
            ws,
            &path,
            &[],
        );
        assert_eq!(unknown.unwrap_err().code, "unknown_key");

        let bad_enum = apply(
            &[PresetOp::Set {
                path: "reasoning_effort".to_string(),
                value: Json::String("ultra".to_string()),
            }],
            &startup,
            ws,
            &path,
            &[],
        );
        assert_eq!(bad_enum.unwrap_err().code, "bad_value");

        let diy = apply(
            &[PresetOp::SelectPreset {
                name: "diy".to_string(),
            }],
            &startup,
            ws,
            &path,
            &[],
        );
        assert_eq!(diy.unwrap_err().code, "bad_preset");

        let unset_absent = apply(
            &[PresetOp::Unset {
                path: "strict_tool_mode".to_string(),
            }],
            &startup,
            ws,
            &path,
            &[],
        );
        assert_eq!(unset_absent.unwrap_err().code, "not_resettable");

        // File unchanged after rejected batches.
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "model = \"deepseek-chat\"\n"
        );
    }

    #[test]
    fn apply_select_preset_writes_key_and_consumes_alias() {
        // The home is pinned: `apply` loads the user layer, and a developer
        // file named `all.toml` would turn the alias back into a preset.
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _home = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_HOME",
            tmp.path().join("home"),
        );
        let (_dir, path) = temp_config("mode = \"simple\"\n");
        let startup = folded_startup();
        let snap = apply(
            &[PresetOp::SelectPreset {
                name: "all".to_string(),
            }],
            &startup,
            Path::new("/nonexistent-workspace"),
            &path,
            &[],
        )
        .expect("apply");
        let text = std::fs::read_to_string(&path).expect("read back");
        assert!(text.contains("preset = \"all\""));
        assert!(!text.contains("mode ="));
        // The alias stays selectable by name (the desktop entry) but has no
        // card: the fresh snapshot presents it as its tier.
        assert_eq!(snap.selection.selected, "full");
    }

    #[test]
    fn apply_select_preset_writes_a_former_name_under_its_tier() {
        // `selectPreset: "middle"` names the tier by its former name: the
        // key gets the tier's own name, so the next launch has nothing to
        // resolve. The home is pinned because `apply` loads the user layer.
        let _lock = codesmith_agent_runtime::test_support::lock_test_env();
        let tmp = tempfile::tempdir().expect("tempdir");
        let _home = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_HOME",
            tmp.path().join("home"),
        );
        let (_dir, path) = temp_config("");
        let startup = folded_startup();
        let snap = apply(
            &[PresetOp::SelectPreset {
                name: "middle".to_string(),
            }],
            &startup,
            Path::new("/nonexistent-workspace"),
            &path,
            &[],
        )
        .expect("apply");
        let text = std::fs::read_to_string(&path).expect("read back");
        assert!(text.contains("preset = \"full\""), "{text}");
        assert!(!text.contains("middle"), "{text}");
        assert_eq!(snap.selection.selected, "full");
    }

    #[test]
    fn apply_set_null_unsets_and_generic_edit_needs_presence() {
        let (_dir, path) = temp_config("[mystery]\nkeep = 1\n");
        let startup = folded_startup();
        let ws = Path::new("/nonexistent-workspace");

        // set null == unset for a file-present key.
        let snap = apply(
            &[PresetOp::Set {
                path: "mystery.keep".to_string(),
                value: Json::Null,
            }],
            &startup,
            ws,
            &path,
            &[],
        )
        .expect("apply null-unset");
        assert!(
            snap.file_tree.get("mystery").is_none()
                || snap.file_tree["mystery"].get("keep").is_none()
        );

        // A file-present non-catalog key may be edited generically…
        let (_d2, p2) = temp_config("[mystery]\nkeep = 1\n");
        apply(
            &[PresetOp::Set {
                path: "mystery.keep".to_string(),
                value: Json::Number(2.into()),
            }],
            &startup,
            ws,
            &p2,
            &[],
        )
        .expect("generic edit of present key");

        // …but a wholly new non-catalog key cannot be conjured.
        let err = apply(
            &[PresetOp::Set {
                path: "mystery.appeared".to_string(),
                value: Json::Bool(true),
            }],
            &startup,
            ws,
            &p2,
            &[],
        )
        .unwrap_err();
        assert_eq!(err.code, "unknown_key");
    }
}
