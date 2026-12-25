//! `llm/listConfigurableProviders` / `llm/listProviders` /
//! `llm/discoverModels`, and the `llm-pi-ai` settings namespace they feed —
//! the vendored Models settings page over CodeSmith's provider config.
//!
//! The page's generic OpenAI-compatible editor keys its layout on the
//! namespace name `llm-pi-ai` exactly (anything else renders a hint-only
//! "unknown" card), so the bridge serves that name over config.toml's
//! `[providers]` tables:
//!
//! - the namespace **value** is `{providers: {<route>: profile}}` where a
//!   route is a builtin provider slug or a `[[providers.custom]]` id, and a
//!   profile is `{apiKeyEnv?, displayName?, api?, baseURL?, models: […]}`.
//!   `apiKeyEnv` is the page's own `<ROUTE>_API_KEY` derivation (never
//!   persisted — it is recomputable): always present on a key-requiring
//!   builtin, present on a custom route only when that route actually has a
//!   credential (an inline `api_key` the runtime reads, or a store/env
//!   secret under its slot) — a keyless gateway keeps the create card's
//!   provider-native-auth posture instead of showing the missing-key dot).
//!   `api` is the route's wire protocol — a `CustomApi` identifier, persisted
//!   as the entry's `api` (a route declared before the field existed reads as
//!   `openai-completions`) and the value the runtime builds the route's client
//!   from — and
//!   `models` carries the route's available-models catalog (the backend's
//!   `GET /v1/models/catalog`, rows in stored order — the first is the
//!   route's default). A route with no catalog rows shows config.toml's
//!   single `model` as its one row (`id` ← `model`, `name` ←
//!   `display_model`, `contextWindow` ← `context_window`, an `input`
//!   naming `image` ← `vision = true`), so a CLI-configured provider
//!   still lists.
//! - **writes** are the page's path ops against `providers.<route>`
//!   (`settings/mutate`, dispatched in `settings.rs`), applied surgically
//!   through `toml_edit` so comments, unknown keys, and CLI-owned fields
//!   elsewhere in config.toml survive byte-for-byte. A `models` write is
//!   two writes: the whole list goes to the backend's
//!   `PUT /v1/models/catalog/{route}` (the catalog), and the first row is
//!   mirrored into `[providers.<route>]` as the default model, so a CLI
//!   without the catalog keeps a default.
//! - the **schema envelope** mirrors upstream pi-ai's Config shape closely
//!   enough for the page's probes — `providers.<route>.api` (the protocol
//!   union) among them — while `models[].reasoningEfforts` is deliberately
//!   absent: CodeSmith configures no per-model reasoning levels, so the
//!   page hides that column instead of letting it edit a field nothing
//!   reads.
//!
//! Known limitations, beside the module docs above: a write carrying a
//! row's `maxTokens` is refused rather than silently dropped (CodeSmith
//! derives the output cap from the model's context window); the catalog
//! write lands after the config.toml write, so a catalog refusal leaves the
//! mirrored default in place; catalog rows are listed by `/v1/models` at
//! once, but a running backend's `main_model` resolution is a load-time
//! snapshot of them — a new row resolves after a restart, like provider
//! edits; provider edits are
//! load-time state for the runtime, so a running `codesmith serve` sees them
//! only after a restart; a hand-declared custom route is served by the
//! backend its `api` names — `resolve_llm_client` falls back to
//! `codesmith-providers::custom` when the registry holds no factory for the
//! id, so no `providers.toml` entry is needed (an `anthropic-messages` route
//! reports `provider_name` `anthropic`, its shaper's family, not its id).
//! Credential precedence is the runtime's (config.toml's inline
//! `api_key`, then the environment, then the credential store): a key saved
//! on the Models page is live for the next backend start — see
//! `credentials.rs`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use toml_edit::{DocumentMut, Item, Table};

use codesmith_config::{
    CustomApi, ProviderKind, ProvidersToml, custom_endpoint_provider_default,
    provider_accepts_root_api_key, provider_is_self_hosted, resolve_config_path,
};
use codesmith_secrets::Secrets;

use super::credentials::ref_of_slot;
use super::{HostState, rpc_error, rpc_ok};

/// The settings namespace the vendored page's editor layout is keyed on.
pub const NS: &str = "llm-pi-ai";

/// The wire protocols a custom route may declare — `CustomApi`'s
/// identifiers, in the picker's order: the schema union lists them, the
/// config write stores one, and the runtime builds the matching backend.
const CUSTOM_PROTOCOLS: [CustomApi; 4] = CustomApi::ALL;

/// The schema identifier of one protocol.
fn protocol_id(api: CustomApi) -> &'static str {
    api.as_str()
}

/// The protocol a profile's `api` value names; `None` for a value outside the
/// union (the write is refused, never coerced).
fn protocol_of(value: &Value) -> Option<CustomApi> {
    let text = value.as_str()?;
    CUSTOM_PROTOCOLS
        .into_iter()
        .find(|api| api.as_str() == text)
}

/// One row of the backend's available-models catalog (`GET/PUT
/// /v1/models/catalog`; `codesmith_state::AvailableModel` on the wire):
/// what a route's `models` write hands on and its view reads from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct CatalogRow {
    /// The route the backend listed the row under — read-side only; the
    /// PUT path names the route.
    #[serde(default, skip_serializing)]
    pub provider: String,
    pub model_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub context_window: Option<i64>,
    #[serde(default)]
    pub vision: bool,
}

/// A route's whole model list as an op batch left it — the catalog write
/// `settings.rs` sends once config.toml has landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogWrite {
    pub route: String,
    pub rows: Vec<CatalogRow>,
}

/// The builtin route a slug names, if any (exact slugs only — the runtime's
/// alias spellings are not settings keys).
fn builtin_kind(slug: &str) -> Option<ProviderKind> {
    ProviderKind::ALL
        .iter()
        .find(|k| k.as_str() == slug)
        .copied()
}

/// The `[providers.<key>]` table name for one builtin — the serde field
/// name of `ProvidersToml`, derived from the variant so the two can never
/// drift apart ("NvidiaNim" -> "nvidia_nim").
fn toml_key(kind: ProviderKind) -> String {
    let variant = format!("{kind:?}");
    let mut out = String::new();
    for ch in variant.chars() {
        if ch.is_ascii_uppercase() && !out.is_empty() {
            out.push('_');
        }
        out.push(ch.to_ascii_lowercase());
    }
    out
}

/// The schemastery `toJSON()` envelope for the namespace, shaped after
/// upstream pi-ai's `Config` (a volatile `providers` dict of profile
/// objects) with only the fields the page and this bridge actually read or
/// write. Field ids and probe paths must track the vendored
/// `store.ts`/`ProviderEditor.tsx` reads.
const SCHEMA: &str = r#"{"uid":1,"refs":{
"1":{"type":"object","meta":{"default":{}},"dict":{"providers":2}},
"2":{"type":"dict","meta":{"default":{},"volatile":true},"sKey":3,"inner":4},
"3":{"type":"string","meta":{}},
"4":{"type":"object","meta":{"default":{}},"dict":{"apiKeyEnv":5,"displayName":6,"api":7,"baseURL":8,"models":9}},
"5":{"type":"string","meta":{"role":"credential-ref"}},
"6":{"type":"string","meta":{}},
"7":{"type":"union","meta":{},"list":[10,20,21,22]},
"8":{"type":"string","meta":{}},
"9":{"type":"array","meta":{"default":[]},"inner":11},
"10":{"type":"const","meta":{"required":true},"value":"openai-completions"},
"11":{"type":"object","meta":{"default":{}},"dict":{"id":12,"name":13,"contextWindow":14,"maxTokens":15,"input":16}},
"12":{"type":"string","meta":{"required":true}},
"13":{"type":"string","meta":{}},
"14":{"type":"number","meta":{"step":1,"min":1}},
"15":{"type":"number","meta":{"step":1,"min":1}},
"16":{"type":"array","meta":{"default":[]},"inner":17},
"17":{"type":"union","meta":{},"list":[18,19]},
"18":{"type":"const","meta":{"required":true},"value":"text"},
"19":{"type":"const","meta":{"required":true},"value":"image"},
"20":{"type":"const","meta":{"required":true},"value":"openai-responses"},
"21":{"type":"const","meta":{"required":true},"value":"anthropic-messages"},
"22":{"type":"const","meta":{"required":true},"value":"google-gemini"}
}}"#;

/// The config.toml the bridge reads and writes (the same resolution
/// `codesmith serve` uses: `CODESMITH_CONFIG_PATH`, then the CodeSmith
/// home).
pub fn config_path() -> Result<PathBuf> {
    resolve_config_path(None)
}

fn read_config(path: &Path) -> Result<DocumentMut> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        // No config yet: the dormant posture, not a failure.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    text.parse()
        .with_context(|| format!("parse {}", path.display()))
}

/// The typed `[providers]` view (unknown keys inside it ignored — the
/// bridge never serializes the whole file, it edits it in place). The
/// table is re-rooted as a document so its entries deserialize straight
/// into `ProvidersToml`'s per-provider fields.
fn providers_toml(doc: &DocumentMut) -> Result<ProvidersToml> {
    let Some(item) = doc.get("providers") else {
        return Ok(ProvidersToml::default());
    };
    if item.is_none() {
        return Ok(ProvidersToml::default());
    }
    let Some(table) = item.as_table() else {
        anyhow::bail!("the [providers] entry is not a table");
    };
    let mut root = DocumentMut::new();
    for (key, value) in table.iter() {
        root.insert(key, value.clone());
    }
    toml_edit::de::from_document(root).context("parse the [providers] tables")
}

// === Namespace view ========================================================

/// The `llm-pi-ai` namespace view for `settings/describe`: the resolved
/// value is the live config, every configured route is user-layer (the
/// composition base is empty — removal restores defaults). `has_secret`
/// answers whether a route slot has a credential in the store/environment;
/// it is consulted for custom routes only (builtins carry `apiKeyEnv`
/// unconditionally, and refusing them a key would hide the missing-key dot
/// they exist to show).
/// The `llm-pi-ai` namespace view over the backend's available-models
/// `catalog`: a route with rows there lists them; one without falls back to
/// config.toml's single model.
pub fn namespace_view_with_catalog(
    revision: u64,
    has_secret: &dyn Fn(&str) -> bool,
    catalog: &[CatalogRow],
) -> Result<Value> {
    namespace_view_at(&config_path()?, revision, has_secret, catalog)
}

pub(super) fn namespace_view_at(
    path: &Path,
    revision: u64,
    has_secret: &dyn Fn(&str) -> bool,
    catalog: &[CatalogRow],
) -> Result<Value> {
    let doc = read_config(path)?;
    let providers = providers_value(&doc, has_secret, catalog)?;
    let mut view = json!({
        "autoGenerate": true,
        "ns": NS,
        "schema": serde_json::from_str::<Value>(SCHEMA).expect("llm-pi-ai schema envelope"),
        "value": { "providers": providers },
        "base": { "providers": {} },
        "applies": "live",
        "secrets": [],
        "revision": revision,
    });
    if !providers.is_empty() {
        view["user"] = json!({ "providers": providers });
    }
    Ok(view)
}

/// The providers map the namespace value and user layer share: builtin
/// providers with any configured field, plus every `[[providers.custom]]`
/// entry. Key-requiring builtin routes (everything but the self-hosted
/// runtimes) carry the derived `apiKeyEnv`; self-hosted ones carry none, so
/// the row asks for no key. A custom route names a reference only when it
/// has a credential (the runtime's inline key, or a store/env secret), which
/// keeps a keyless gateway out of the red-dot state the create card avoids
/// by not naming one.
fn providers_value(
    doc: &DocumentMut,
    has_secret: &dyn Fn(&str) -> bool,
    catalog: &[CatalogRow],
) -> Result<Map<String, Value>> {
    let typed = providers_toml(doc)?;
    let mut providers = Map::new();
    for kind in ProviderKind::ALL {
        let config = typed.for_provider(kind);
        let configured = config.api_key.as_deref().is_some_and(|v| !v.is_empty())
            || config.base_url.as_deref().is_some_and(|v| !v.is_empty())
            || config.model.as_deref().is_some_and(|v| !v.is_empty())
            || config.auth_mode.as_deref().is_some_and(|v| !v.is_empty())
            || !config.http_headers.is_empty();
        if !configured {
            continue;
        }
        let mut profile = Map::new();
        if !provider_is_self_hosted(kind) {
            profile.insert("apiKeyEnv".into(), json!(ref_of_slot(kind.as_str())));
        }
        if let Some(url) = non_empty(config.base_url.as_deref()) {
            profile.insert("baseURL".into(), json!(url));
        }
        insert_model_rows(
            &mut profile,
            builtin_table(doc, &toml_key(kind)),
            catalog,
            kind.as_str(),
        );
        providers.insert(kind.as_str().to_string(), Value::Object(profile));
    }
    for custom in &typed.custom {
        let mut profile = Map::new();
        if inline_key_configured(doc, &custom.id) || has_secret(&custom.id) {
            profile.insert("apiKeyEnv".into(), json!(ref_of_slot(&custom.id)));
        }
        if let Some(name) = non_empty(custom.display_name.as_deref()) {
            profile.insert("displayName".into(), json!(name));
        }
        profile.insert("api".into(), json!(protocol_id(custom.api())));
        if let Some(url) = non_empty(custom.base_url.as_deref()) {
            profile.insert("baseURL".into(), json!(url));
        }
        insert_model_rows(
            &mut profile,
            custom_table(doc, &custom.id),
            catalog,
            &custom.id,
        );
        providers.insert(custom.id.clone(), Value::Object(profile));
    }
    Ok(providers)
}

/// The `models` of one profile: the route's catalog rows when it has any
/// (the page shows `name`/`contextWindow` only where set, and `input` from
/// `vision`); otherwise config.toml's single model as the one row.
fn insert_model_rows(
    profile: &mut Map<String, Value>,
    table: Option<&Table>,
    catalog: &[CatalogRow],
    route: &str,
) {
    let rows: Vec<Value> = catalog
        .iter()
        .filter(|row| row.provider == route)
        .map(|row| {
            let mut mapped = Map::new();
            mapped.insert("id".into(), json!(row.model_id));
            if let Some(name) = non_empty(row.display_name.as_deref()) {
                mapped.insert("name".into(), json!(name));
            }
            if let Some(window) = row.context_window.filter(|window| *window > 0) {
                mapped.insert(
                    "contextWindow".into(),
                    json!(u64::try_from(window).unwrap_or(0)),
                );
            }
            mapped.insert(
                "input".into(),
                json!(if row.vision {
                    vec!["text", "image"]
                } else {
                    vec!["text"]
                }),
            );
            Value::Object(mapped)
        })
        .collect();
    if !rows.is_empty() {
        profile.insert("models".into(), Value::Array(rows));
        return;
    }
    insert_model_row(profile, table);
}

/// The config.toml single model as the profile's one row: `[]` when the
/// table names none (serve the provider's default).
fn insert_model_row(profile: &mut Map<String, Value>, table: Option<&Table>) {
    let Some(table) = table else {
        profile.insert("models".into(), json!([]));
        return;
    };
    let Some(model) = table.get("model").and_then(|v| v.as_str()) else {
        profile.insert("models".into(), json!([]));
        return;
    };
    if model.is_empty() {
        profile.insert("models".into(), json!([]));
        return;
    }
    let mut row = Map::new();
    row.insert("id".into(), json!(model));
    if let Some(name) = table.get("display_model").and_then(|v| v.as_str()) {
        row.insert("name".into(), json!(name));
    }
    if let Some(window) = table.get("context_window").and_then(|v| v.as_integer()) {
        row.insert(
            "contextWindow".into(),
            json!(u64::try_from(window).unwrap_or(0)),
        );
    }
    match table.get("vision").and_then(|v| v.as_bool()) {
        Some(true) => {
            row.insert("input".into(), json!(["text", "image"]));
        }
        Some(false) => {
            row.insert("input".into(), json!(["text"]));
        }
        None => {}
    }
    profile.insert("models".into(), Value::Array(vec![Value::Object(row)]));
}

fn builtin_table<'a>(doc: &'a DocumentMut, toml_key: &str) -> Option<&'a Table> {
    doc.get("providers")?.get(toml_key)?.as_table()
}

fn custom_table<'a>(doc: &'a DocumentMut, id: &str) -> Option<&'a Table> {
    doc.get("providers")?
        .get("custom")?
        .as_array_of_tables()?
        .iter()
        .find(|entry| entry.get("id").and_then(|v| v.as_str()) == Some(id))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.trim().is_empty())
}

/// The CLI's legacy "this key lives in the credential store" placeholder
/// (`crates/cli/src/config.rs`); a table holding it names no inline key.
const KEYRING_SENTINEL: &str = "__KEYRING__";

fn inline_key(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        let value = value.trim();
        !value.is_empty() && value != KEYRING_SENTINEL
    })
}

/// Whether config.toml carries an inline API key the runtime would send for
/// `route`: a builtin provider table, a `[[providers.custom]]` entry, or the
/// root `api_key` where the runtime accepts it (the legacy root-key builtin,
/// and the selected `custom_provider`). Read-only — the value never leaves
/// this predicate.
fn inline_key_configured(doc: &DocumentMut, route: &str) -> bool {
    if let Some(kind) = builtin_kind(route) {
        let provider_key = builtin_table(doc, &toml_key(kind))
            .and_then(|table| table.get("api_key"))
            .and_then(|value| value.as_str());
        let root_key = provider_accepts_root_api_key(kind)
            .then(|| doc.get("api_key").and_then(|value| value.as_str()))
            .flatten();
        return inline_key(provider_key) || inline_key(root_key);
    }
    let entry_key = custom_table(doc, route)
        .and_then(|table| table.get("api_key"))
        .and_then(|value| value.as_str());
    if inline_key(entry_key) {
        return true;
    }
    doc.get("custom_provider").and_then(|value| value.as_str()) == Some(route)
        && inline_key(doc.get("api_key").and_then(|value| value.as_str()))
}

/// The subset of `slots` whose config.toml carries an inline key. Used by
/// `credentials/describe` so a route the CLI configured directly reports
/// configured — the runtime sends that key, even though this page never
/// stored it. Values never leave this function.
pub(crate) fn inline_key_slots(slots: &[String]) -> Result<HashSet<String>> {
    let doc = read_config(&config_path()?)?;
    Ok(slots
        .iter()
        .filter(|slot| inline_key_configured(&doc, slot))
        .cloned()
        .collect())
}

/// The credential-presence probe the namespace view uses: a route slot
/// resolves in the page's credential store or the environment. The value is
/// dropped immediately; only its presence reaches the view.
pub fn credential_probe() -> impl Fn(&str) -> bool {
    let secrets = Secrets::auto_detect();
    move |slot| secrets.resolve(slot).is_some()
}

// === Mutate (config.toml writes) ===========================================

/// Apply the page's `settings/mutate` path ops for `llm-pi-ai` onto
/// config.toml, and name the catalog writes the batch implies — every op is
/// applied to the document before anything is written, so a refused op
/// changes nothing. Surgical `toml_edit` edits only — everything the bridge
/// does not own (comments, other tables, unknown keys) survives.
pub fn apply_ops(ops: &[Value]) -> Result<Vec<CatalogWrite>, String> {
    let path = config_path().map_err(|err| format!("resolve config.toml: {err:#}"))?;
    apply_ops_at(&path, ops)
}

fn apply_ops_at(path: &Path, ops: &[Value]) -> Result<Vec<CatalogWrite>, String> {
    let mut doc = read_config(path).map_err(|err| format!("read config.toml: {err:#}"))?;
    let mut writes: Vec<CatalogWrite> = Vec::new();
    for op in ops {
        let write = apply_one(&mut doc, op).map_err(|message| format!("llm-pi-ai: {message}"))?;
        if let Some(write) = write {
            // A route written twice in one batch keeps its last list: the
            // catalog write is the whole list, so the last op is the state.
            writes.retain(|existing| existing.route != write.route);
            writes.push(write);
        }
    }
    codesmith_config::write_config_file_private(path, &doc.to_string())
        .map_err(|err| format!("write {}: {err:#}", path.display()))?;
    Ok(writes)
}

/// One op: `None` when it touched no model list, else the route's whole list
/// as the op left it (empty for a cleared or removed route).
fn apply_one(doc: &mut DocumentMut, op: &Value) -> Result<Option<CatalogWrite>, String> {
    let kind = op.get("op").and_then(Value::as_str).unwrap_or_default();
    let segments = op
        .get("path")
        .and_then(Value::as_array)
        .map(|path| path.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    let route_write = |route: &str, rows: Option<Vec<CatalogRow>>| {
        rows.map(|rows| CatalogWrite {
            route: route.to_string(),
            rows,
        })
    };
    match (kind, segments.as_slice()) {
        ("set", ["providers", route]) => {
            set_whole_profile(doc, route, op.get("value").unwrap_or(&Value::Null))
        }
        // A removed route takes its catalog rows with it.
        ("unset", ["providers", route]) => {
            remove_profile(doc, route).map(|_| route_write(route, Some(Vec::new())))
        }
        ("set", ["providers", route, field]) => {
            set_profile_field(doc, route, field, op.get("value"))
                .map(|rows| route_write(route, rows))
        }
        ("unset", ["providers", route, field]) => {
            set_profile_field(doc, route, field, None).map(|rows| route_write(route, rows))
        }
        _ => Err(format!(
            "settings op {kind:?} at {segments:?} is not a providers profile write"
        )),
    }
}

/// A valid route id for a newly declared custom provider: the same shape
/// the vendored create card enforces (a lowercase stem the credential
/// reference grammar can carry).
fn valid_custom_route(route: &str) -> bool {
    let bytes = route.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && !route.ends_with('-')
        && !route.contains("--")
}

/// Take the page's `models` array for one route: the whole list is the
/// catalog write the caller sends on (`settings.rs` →
/// `PUT /v1/models/catalog/{route}`), and the FIRST row is mirrored into
/// the provider table as the route's default model (`model` /
/// `display_model` / `context_window` / `vision`), so a CLI without the
/// catalog keeps a default; zero rows clear that mirror. A field no row
/// could hold is a refusal, not a silent drop: a `maxTokens` (CodeSmith
/// derives the output cap from the context window), a blank id, or an id
/// listed twice (the catalog keys on it).
fn write_models(table: &mut Table, models: &Value) -> Result<Vec<CatalogRow>, String> {
    let clear = |table: &mut Table| {
        for key in ["model", "display_model", "context_window", "vision"] {
            table.remove(key);
        }
    };
    let Some(rows) = models.as_array() else {
        clear(table);
        return Ok(Vec::new());
    };
    let mut rows_out = Vec::with_capacity(rows.len());
    let mut seen = HashSet::new();
    for row in rows {
        if row.get("maxTokens").is_some_and(|value| !value.is_null()) {
            return Err(
                "a model row's maxTokens has no config.toml home; CodeSmith derives the \
                 output cap from the model's context window (clear the field to save)"
                    .into(),
            );
        }
        let Some(id) = row
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return Err("a model row without an id cannot be saved".into());
        };
        if !seen.insert(id) {
            return Err(format!(
                "model id {id:?} is listed twice; the catalog keys on it"
            ));
        }
        rows_out.push(CatalogRow {
            provider: String::new(),
            model_id: id.to_string(),
            display_name: non_empty(row.get("name").and_then(Value::as_str)).map(str::to_string),
            context_window: row
                .get("contextWindow")
                .and_then(Value::as_u64)
                .and_then(|window| i64::try_from(window).ok())
                .filter(|window| *window > 0),
            vision: row
                .get("input")
                .and_then(Value::as_array)
                .is_some_and(|input| input.iter().any(|m| m.as_str() == Some("image"))),
        });
    }
    match rows_out.first() {
        None => clear(table),
        Some(first) => {
            let name = first.display_name.clone().map(Value::String);
            let window = first
                .context_window
                .map(|window| json!(u64::try_from(window).unwrap_or(0)));
            table["model"] = toml_edit::value(first.model_id.as_str());
            set_optional_string(table, "display_model", name.as_ref());
            set_optional_integer(table, "context_window", window.as_ref());
            table["vision"] = toml_edit::value(first.vision);
        }
    }
    Ok(rows_out)
}

fn set_optional_string(table: &mut Table, key: &str, value: Option<&Value>) {
    match value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(text) => table[key] = toml_edit::value(text),
        None => {
            table.remove(key);
        }
    }
}

fn set_optional_integer(table: &mut Table, key: &str, value: Option<&Value>) {
    match value
        .and_then(Value::as_u64)
        .and_then(|v| i64::try_from(v).ok())
        .filter(|v| *v > 0)
    {
        Some(number) => table[key] = toml_edit::value(number),
        None => {
            table.remove(key);
        }
    }
}

/// `["providers", route] = profile` — the create card's whole-profile write
/// and the editor's native-profile materialization (`{}`). The catalog
/// write is `Some` only when the profile carried `models`: a materialization
/// does not clear a route's catalog.
fn set_whole_profile(
    doc: &mut DocumentMut,
    route: &str,
    value: &Value,
) -> Result<Option<CatalogWrite>, String> {
    let profile = value.as_object().ok_or_else(|| {
        format!("providers.{route} must be set to a profile object, not a scalar")
    })?;
    if let Some(kind) = builtin_kind(route) {
        let key = toml_key(kind);
        let providers = providers_table(doc);
        let table = providers
            .entry(key.as_str())
            .or_insert_with(|| Item::Table(Table::new()));
        let table = table
            .as_table_mut()
            .ok_or_else(|| format!("providers.{key} is not a table"))?;
        return write_profile_fields(table, route, profile, false).map(|rows| {
            rows.map(|rows| CatalogWrite {
                route: route.to_string(),
                rows,
            })
        });
    }
    // A custom route: the declaration IS the entry.
    let taken = custom_ids(doc).iter().any(|id| id == route);
    if !taken {
        if !valid_custom_route(route) {
            return Err(format!(
                "route {route:?} is not a valid custom provider id (lowercase letters, digits, dashes)"
            ));
        }
        if non_empty(profile.get("baseURL").and_then(Value::as_str)).is_none() {
            return Err(format!(
                "a custom provider needs a baseURL (set providers.{route}.baseURL)"
            ));
        }
    }
    let providers = providers_table(doc);
    let customs = providers
        .entry("custom")
        .or_insert_with(|| Item::ArrayOfTables(toml_edit::ArrayOfTables::new()));
    let customs = customs
        .as_array_of_tables_mut()
        .ok_or_else(|| "providers.custom is not an array of tables".to_string())?;
    let existing = customs
        .iter_mut()
        .find(|entry| entry.get("id").and_then(|v| v.as_str()) == Some(route));
    let catalog_write = |rows: Option<Vec<CatalogRow>>| {
        rows.map(|rows| CatalogWrite {
            route: route.to_string(),
            rows,
        })
    };
    match existing {
        Some(entry) => write_profile_fields(entry, route, profile, true).map(catalog_write),
        None => {
            let mut fresh = Table::new();
            fresh["id"] = toml_edit::value(route);
            customs.push(fresh);
            let entry = customs
                .iter_mut()
                .find(|entry| entry.get("id").and_then(|v| v.as_str()) == Some(route))
                .expect("the entry was just pushed");
            write_profile_fields(entry, route, profile, true).map(catalog_write)
        }
    }
}

/// The field mapping shared by whole-profile sets and per-field ops.
/// `custom` names a `[[providers.custom]]` entry (the only routes that may
/// carry `displayName`/`api`); a field with no config home is refused —
/// `apiKeyEnv` is the page's own derivation (validated, never stored) and
/// `maxTokens`/`input` extras live inside the model row mapping. Returns
/// the route's model list when the profile carried `models` (the catalog
/// write), `None` when it did not.
fn write_profile_fields(
    table: &mut Table,
    route: &str,
    profile: &Map<String, Value>,
    custom: bool,
) -> Result<Option<Vec<CatalogRow>>, String> {
    let mut models = None;
    for (field, value) in profile {
        match field.as_str() {
            "apiKeyEnv" => {
                if value.as_str() != Some(&ref_of_slot(route)) {
                    return Err(format!(
                        "providers.{route}.apiKeyEnv must be {} (the page's own derivation)",
                        ref_of_slot(route)
                    ));
                }
            }
            "baseURL" => set_optional_string(table, "base_url", Some(value)),
            "models" => models = Some(write_models(table, value)?),
            "displayName" if custom => set_optional_string(table, "display_name", Some(value)),
            "api" if custom => match protocol_of(value) {
                Some(api) => table["api"] = toml_edit::value(protocol_id(api)),
                // An unset (the editor's per-field op) clears the stored
                // protocol; the route falls back to the default on read.
                None if value.is_null() => {
                    table.remove("api");
                }
                None => {
                    return Err(format!(
                        "providers.{route}.api must be one of {} (the protocols CodeSmith custom routes speak)",
                        CUSTOM_PROTOCOLS
                            .iter()
                            .map(|api| protocol_id(*api))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            },
            other => {
                return Err(format!(
                    "providers.{route}.{other} has no config.toml mapping"
                ));
            }
        }
    }
    Ok(models)
}

/// `["providers", route, field]` set/unset — the editor's per-field ops.
/// The model list (`Some`) only when the field is `models`.
fn set_profile_field(
    doc: &mut DocumentMut,
    route: &str,
    field: &str,
    value: Option<&Value>,
) -> Result<Option<Vec<CatalogRow>>, String> {
    // The page's derived credential reference: its ops are no-ops on config.
    if field == "apiKeyEnv" {
        return Ok(None);
    }
    let custom = custom_ids(doc).iter().any(|id| id == route);
    // An unset becomes the write that clears the field's config keys.
    let mut single = Map::new();
    match (field, value) {
        (_, Some(value)) => {
            single.insert(field.to_string(), value.clone());
        }
        ("baseURL", None) => {
            single.insert("baseURL".into(), Value::String(String::new()));
        }
        ("models", None) => {
            single.insert("models".into(), json!([]));
        }
        ("displayName", None) if custom => {
            single.insert("displayName".into(), Value::String(String::new()));
        }
        ("api", None) if custom => {
            single.insert("api".into(), Value::Null);
        }
        (other, None) => {
            return Err(format!(
                "providers.{route}.{other} has no config.toml mapping"
            ));
        }
    }
    if let Some(kind) = builtin_kind(route) {
        let key = toml_key(kind);
        if value.is_none() && builtin_table(doc, &key).is_none() {
            // Clearing a field of a provider with no table: nothing to clear.
            return Ok(None);
        }
        let providers = providers_table(doc);
        let table = providers
            .entry(key.as_str())
            .or_insert_with(|| Item::Table(Table::new()));
        let table = table
            .as_table_mut()
            .ok_or_else(|| format!("providers.{key} is not a table"))?;
        return write_profile_fields(table, route, &single, false);
    }
    let customs = doc
        .get_mut("providers")
        .and_then(|p| p.get_mut("custom"))
        .and_then(Item::as_array_of_tables_mut)
        .ok_or_else(|| "providers.custom is not an array of tables".to_string())?;
    let entry = customs
        .iter_mut()
        .find(|entry| entry.get("id").and_then(|v| v.as_str()) == Some(route))
        .ok_or_else(|| {
            format!("route {route:?} is neither a builtin provider nor a declared custom provider")
        })?;
    write_profile_fields(entry, route, &single, true)
}

/// Remove one provider entirely: a builtin's table (restoring its defaults)
/// or a `[[providers.custom]]` entry.
fn remove_profile(doc: &mut DocumentMut, route: &str) -> Result<(), String> {
    if let Some(kind) = builtin_kind(route) {
        if let Some(providers) = doc.get_mut("providers").and_then(Item::as_table_mut) {
            providers.remove(toml_key(kind).as_str());
        }
        return Ok(());
    }
    let customs = doc
        .get_mut("providers")
        .and_then(|p| p.get_mut("custom"))
        .and_then(Item::as_array_of_tables_mut)
        .ok_or_else(|| "providers.custom is not an array of tables".to_string())?;
    let index = customs
        .iter()
        .position(|entry| entry.get("id").and_then(|v| v.as_str()) == Some(route))
        .ok_or_else(|| format!("no custom provider {route:?} to remove"))?;
    customs.remove(index);
    Ok(())
}

fn providers_table(doc: &mut DocumentMut) -> &mut Table {
    doc.entry("providers")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .expect("providers is a table")
}

fn custom_ids(doc: &DocumentMut) -> Vec<String> {
    doc.get("providers")
        .and_then(|p| p.get("custom"))
        .and_then(Item::as_array_of_tables)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get("id").and_then(|v| v.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

// === llm/* endpoints =======================================================

/// `llm/listConfigurableProviders` — the directory the page joins with live
/// routes: every builtin provider (declared `false` — the runtime ships
/// them) plus every `[[providers.custom]]` entry (declared `true`). The
/// directory reads config.toml — blocking file I/O, parked off the async
/// workers the way every other config read here is.
pub async fn list_configurable_providers() -> Value {
    match tokio::task::spawn_blocking(directory_entries).await {
        Ok(Ok(entries)) => rpc_ok(entries),
        Ok(Err(err)) => rpc_error(
            "gateway/internal",
            format!("llm/listConfigurableProviders: {err:#}"),
        ),
        Err(err) => rpc_error(
            "gateway/internal",
            format!("llm/listConfigurableProviders join failed: {err}"),
        ),
    }
}

fn directory_entries() -> Result<Value> {
    let doc = read_config(&config_path()?)?;
    directory_entries_at(&doc)
}

fn directory_entries_at(doc: &DocumentMut) -> Result<Value> {
    let typed = providers_toml(doc)?;
    let mut entries = Vec::new();
    for kind in ProviderKind::ALL {
        let mut entry = json!({
            "provider": kind.as_str(),
            "displayName": kind.display_name(),
            "settingsNs": NS,
            "settingsPath": ["providers", kind.as_str()],
            "declared": false,
        });
        if let Some(url) = custom_endpoint_provider_default(kind) {
            entry["defaultBaseURL"] = json!(url);
        }
        entries.push(entry);
    }
    for custom in &typed.custom {
        entries.push(json!({
            "provider": custom.id,
            "displayName": custom.display_name.clone().unwrap_or_else(|| custom.id.clone()),
            "settingsNs": NS,
            "settingsPath": ["providers", custom.id],
            "declared": true,
        }));
    }
    Ok(Value::Array(entries))
}

/// `llm/listProviders` — the routes the runtime actually serves, from its
/// model catalog.
pub async fn list_providers(host: &HostState) -> Value {
    match host.backend.get::<Value>("/v1/models").await {
        Ok(models) => {
            let mut ids: Vec<String> = Vec::new();
            if let Some(rows) = models.as_array() {
                for row in rows {
                    if let Some(provider) = row.get("provider").and_then(Value::as_str) {
                        if !ids.iter().any(|id| id == provider) {
                            ids.push(provider.to_string());
                        }
                    }
                }
            }
            let rows: Vec<Value> = ids
                .iter()
                .map(|id| {
                    json!({
                        "id": id,
                        "name": builtin_kind(id).map(ProviderKind::display_name).unwrap_or(id.as_str()),
                    })
                })
                .collect();
            rpc_ok(Value::Array(rows))
        }
        Err(err) => rpc_error("gateway/internal", format!("llm/listProviders: {err:#}")),
    }
}

/// The draft fields of one `llm/discoverModels` call. The remote takes two
/// parameters (`settingsNs`, `request`), and the gateway packs a client's
/// args object-keyed, so the draft rides under `request` — reading it off the
/// top level always finds an empty draft.
fn discovery_draft(args: &Value) -> (Option<&str>, Option<&str>, Option<&str>, Option<&str>) {
    let request = args.get("request");
    let provider = request
        .and_then(|r| r.get("provider"))
        .and_then(Value::as_str);
    let base_url = request
        .and_then(|r| r.get("baseURL"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty());
    let api_key = request
        .and_then(|r| r.get("apiKey"))
        .and_then(Value::as_str);
    // The create card's protocol picker: which listing dialect to speak.
    let api = request
        .and_then(|r| r.get("api"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|api| !api.is_empty());
    (provider, base_url, api_key, api)
}

/// `llm/discoverModels` — one endpoint interrogation. With a `baseURL` the
/// bridge asks the endpoint's own model listing (OpenAI-compatible
/// `{data: [...]}`); without one, a named route answers from the runtime's
/// catalog, exactly the registry answer the page expects a known route to
/// give.
pub async fn discover_models(host: &HostState, args: &Value) -> Value {
    let ns = args
        .get("settingsNs")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if ns != NS {
        return rpc_error(
            "gateway/arguments-invalid",
            format!("llm/discoverModels: unknown settings namespace {ns:?}"),
        );
    }
    let (provider, base_url, api_key, api) = discovery_draft(args);
    let Some(base_url) = base_url else {
        let Some(provider) = provider else {
            return rpc_error(
                "llm/model-discovery-rejected",
                "llm/discoverModels: a draft with neither a route nor an endpoint has nothing to ask",
            );
        };
        // The route is named in the query: the runtime answers only the
        // active provider's rows on the bare catalog, so every other route's
        // list was empty (a builtin's models could not be fetched without
        // switching to it first).
        return match host
            .backend
            .get::<Value>(&format!(
                "/v1/models?provider={}",
                super::sessions::urlencode(provider)
            ))
            .await
        {
            Ok(models) => {
                let rows = models
                    .as_array()
                    .map(|all| {
                        all.iter()
                            .map(|row| {
                                let mut discovered = json!({ "id": row["id"] });
                                if let Some(window) =
                                    row.get("context_window").and_then(Value::as_u64)
                                {
                                    discovered["contextWindow"] = json!(window);
                                }
                                discovered
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                rpc_ok(Value::Array(rows))
            }
            Err(err) => rpc_error(
                "gateway/internal",
                format!("llm/discoverModels: runtime catalog unavailable: {err:#}"),
            ),
        };
    };
    interrogate_endpoint(base_url, provider, api_key, api).await
}

/// The model-listing endpoint and the headers the key travels in, per
/// protocol. OpenAI's two dialects share `GET {base}/models` with a Bearer;
/// Anthropic lists at `GET {base}/v1/models` behind `x-api-key` and its
/// version header; Gemini at `GET {base}/v1beta/models` behind `x-goog-api-key`
/// (a header, so the key never lands in a URL or a log line). The Anthropic
/// and Gemini roots are normalized the way the runtime's factories normalize
/// them, so a pasted `/v1`, `/v1beta` or `/messages` suffix does not double.
/// A missing key sends no auth header: the endpoint's own refusal answers.
fn listing_endpoint(
    base_url: &str,
    api: Option<&str>,
    api_key: Option<&str>,
) -> (String, Vec<(&'static str, String)>) {
    let root = base_url.trim().trim_end_matches('/');
    let key = |header: &'static str| api_key.map(|key| (header, key.to_string()));
    match api {
        Some("anthropic-messages") => {
            let root = ["/v1/messages", "/messages", "/v1"]
                .iter()
                .find_map(|suffix| root.strip_suffix(suffix))
                .unwrap_or(root);
            (
                format!("{root}/v1/models"),
                key("x-api-key")
                    .into_iter()
                    .chain([("anthropic-version", "2023-06-01".to_string())])
                    .collect(),
            )
        }
        Some("google-gemini") => {
            let root = ["/v1beta", "/v1"]
                .iter()
                .find_map(|suffix| root.strip_suffix(suffix))
                .unwrap_or(root);
            (
                format!("{root}/v1beta/models"),
                key("x-goog-api-key").into_iter().collect(),
            )
        }
        _ => (
            format!("{root}/models"),
            key("authorization")
                .map(|(header, value)| (header, format!("Bearer {value}")))
                .into_iter()
                .collect(),
        ),
    }
}

/// The model rows of one listing body, per protocol. OpenAI-compatible and
/// Anthropic listings carry `{data: [{id, display_name?, context_length?}]}`;
/// ollama spells the window `context_window`. Gemini carries
/// `{models: [{name: "models/<id>", displayName?, inputTokenLimit?,
/// supportedGenerationMethods?}]}`, kept to the rows that answer
/// `generateContent` when the listing says. A listed `max_tokens` is
/// deliberately not advertised (the page's model row would adopt a draft
/// config.toml refuses — no per-model output-cap key).
fn parse_listing(body: &Value, api: Option<&str>) -> Result<Vec<Value>, String> {
    if api == Some("google-gemini") {
        let rows = body
            .get("models")
            .and_then(Value::as_array)
            .ok_or_else(|| "listed no models array".to_string())?;
        return Ok(rows
            .iter()
            .filter(|row| {
                row.get("supportedGenerationMethods")
                    .and_then(Value::as_array)
                    .is_none_or(|methods| {
                        methods
                            .iter()
                            .any(|method| method.as_str() == Some("generateContent"))
                    })
            })
            .filter_map(|row| {
                let id = row
                    .get("name")
                    .and_then(Value::as_str)?
                    .strip_prefix("models/")?;
                let mut discovered = json!({ "id": id });
                if let Some(name) = row.get("displayName").and_then(Value::as_str) {
                    discovered["name"] = json!(name);
                }
                if let Some(window) = row.get("inputTokenLimit").and_then(Value::as_u64) {
                    discovered["contextWindow"] = json!(window);
                }
                Some(discovered)
            })
            .collect());
    }
    let rows = body
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "listed no models data array".to_string())?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let id = row.get("id").and_then(Value::as_str)?;
            let mut discovered = json!({ "id": id });
            if let Some(name) = row
                .get("display_name")
                .or_else(|| row.get("name"))
                .and_then(Value::as_str)
            {
                discovered["name"] = json!(name);
            }
            for key in ["context_length", "context_window"] {
                if let Some(window) = row.get(key).and_then(Value::as_u64) {
                    discovered["contextWindow"] = json!(window);
                    break;
                }
            }
            Some(discovered)
        })
        .collect())
}

/// The protocol's listing endpoint with the key the form typed, else the
/// named route's stored credential (`listing_endpoint` names the URL and the
/// header; `parse_listing` reads the answer).
async fn interrogate_endpoint(
    base_url: &str,
    provider: Option<&str>,
    api_key: Option<&str>,
    api: Option<&str>,
) -> Value {
    let typed_key = api_key.map(str::trim).filter(|key| !key.is_empty());
    let api_key = match typed_key {
        Some(key) => Some(key.to_string()),
        None => match provider {
            Some(provider) => {
                let slot = super::credentials::slot_of_ref(provider);
                tokio::task::spawn_blocking(move || {
                    codesmith_secrets::Secrets::auto_detect().resolve(&slot)
                })
                .await
                .unwrap_or(None)
            }
            None => None,
        },
    };
    let (url, headers) = listing_endpoint(base_url, api, api_key.as_deref());
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("static reqwest client config");
    let mut request = client.get(&url);
    for (name, value) in &headers {
        request = request.header(*name, value);
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(err) => {
            return rpc_error(
                "llm/model-discovery-rejected",
                format!("llm/discoverModels: {url} did not answer: {err}"),
            );
        }
    };
    if !response.status().is_success() {
        return rpc_error(
            "llm/model-discovery-rejected",
            format!("llm/discoverModels: {url} answered {}", response.status()),
        );
    }
    let body: Value = match response.json().await {
        Ok(body) => body,
        Err(err) => {
            return rpc_error(
                "llm/model-discovery-rejected",
                format!("llm/discoverModels: {url} did not answer JSON: {err}"),
            );
        }
    };
    // Only what the bridge can persist is advertised (see parse_listing).
    let models = match parse_listing(&body, api) {
        Ok(models) => models,
        Err(reason) => {
            return rpc_error(
                "llm/model-discovery-rejected",
                format!("llm/discoverModels: {url} {reason}"),
            );
        }
    };
    rpc_ok(Value::Array(models))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cds-llm-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    /// The page's nodeAtPath walk over the envelope, mirrored so the probe
    /// contract is tested, not just the envelope's shape.
    fn node_at<'a>(envelope: &'a Value, path: &[&str]) -> Option<&'a Value> {
        let refs = envelope.get("refs")?;
        let mut node = refs.get(envelope.get("uid")?.to_string())?;
        for key in path {
            node = match node.get("type").and_then(Value::as_str) {
                Some("object") => refs.get(node["dict"][key].to_string()),
                Some("dict" | "array") => refs.get(node["inner"].to_string()),
                _ => None,
            }?;
        }
        Some(node)
    }

    #[test]
    fn discovery_reads_the_object_keyed_request() {
        // `llm/discoverModels(settingsNs, request)` is a two-parameter remote;
        // the gateway packs its args object-keyed, so the draft is nested.
        let args = json!({
            "settingsNs": NS,
            "request": {
                "provider": "openai",
                "baseURL": " http://127.0.0.1:18080/v1 ",
                "apiKey": "sk-typed",
                "api": " anthropic-messages ",
            },
        });
        let (provider, base_url, api_key, api) = discovery_draft(&args);
        assert_eq!(provider, Some("openai"));
        assert_eq!(base_url, Some("http://127.0.0.1:18080/v1"));
        assert_eq!(api_key, Some("sk-typed"));
        assert_eq!(api, Some("anthropic-messages"));
        // A draft with no fields (the add card's first probe) exposes none.
        let empty = json!({ "settingsNs": NS, "request": { "baseURL": "  " } });
        let (provider, base_url, api_key, api) = discovery_draft(&empty);
        assert!(provider.is_none());
        assert!(base_url.is_none());
        assert!(api_key.is_none());
        assert!(api.is_none());
    }

    /// The listing dialect follows the picker: Anthropic and Gemini normalize
    /// a pasted version suffix away and authenticate with their own header,
    /// OpenAI's dialects share the Bearer `{base}/models`; each body shape
    /// reads into the same discovered rows.
    #[test]
    fn listing_follows_the_protocol() {
        let (url, headers) = listing_endpoint(
            "https://api.anthropic.com/v1/",
            Some("anthropic-messages"),
            Some("sk-ant"),
        );
        assert_eq!(url, "https://api.anthropic.com/v1/models");
        assert_eq!(headers[0].0, "x-api-key");
        assert_eq!(headers[1], ("anthropic-version", "2023-06-01".to_string()));
        let (url, headers) = listing_endpoint(
            "https://generativelanguage.googleapis.com/v1beta",
            Some("google-gemini"),
            Some("g-key"),
        );
        assert_eq!(
            url,
            "https://generativelanguage.googleapis.com/v1beta/models"
        );
        assert_eq!(headers, vec![("x-goog-api-key", "g-key".to_string())]);
        for api in [None, Some("openai-completions"), Some("openai-responses")] {
            let (url, headers) = listing_endpoint("https://gw.example/v1/", api, Some("sk"));
            assert_eq!(url, "https://gw.example/v1/models");
            assert_eq!(headers, vec![("authorization", "Bearer sk".to_string())]);
        }
        // A keyless probe sends no auth header.
        let (_, headers) = listing_endpoint("https://gw.example", None, None);
        assert!(headers.is_empty());

        let gemini = json!({ "models": [
            { "name": "models/gemini-2.5-flash", "displayName": "Gemini 2.5 Flash", "inputTokenLimit": 1048576,
              "supportedGenerationMethods": ["generateContent", "countTokens"] },
            { "name": "models/text-embedding-004", "supportedGenerationMethods": ["embedContent"] },
            { "name": "models/gemini-2.5-pro" },
        ] });
        assert_eq!(
            json!(parse_listing(&gemini, Some("google-gemini")).unwrap()),
            json!([
                { "id": "gemini-2.5-flash", "name": "Gemini 2.5 Flash", "contextWindow": 1048576 },
                { "id": "gemini-2.5-pro" },
            ])
        );
        let anthropic = json!({ "data": [{ "type": "model", "id": "claude-sonnet-4-5", "display_name": "Claude Sonnet 4.5" }], "has_more": false });
        assert_eq!(
            json!(parse_listing(&anthropic, Some("anthropic-messages")).unwrap()),
            json!([{ "id": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }])
        );
        // A Gemini-shaped answer to an OpenAI-dialect probe is a refusal, not
        // an empty list the page would read as "no models".
        assert!(parse_listing(&gemini, None).is_err());
        assert!(parse_listing(&anthropic, Some("google-gemini")).is_err());
    }

    /// The protocol picker's value is stored as the entry's `api`, reads back
    /// through the view, unsets to the default, and refuses anything outside
    /// the union — while a builtin route still cannot carry one.
    #[test]
    fn custom_route_api_round_trips() {
        let path = temp_config("api-round-trip");
        std::fs::write(&path, "").unwrap();
        let ops = [json!({
            "op": "set", "path": ["providers", "claude-relay"],
            "value": { "baseURL": "https://relay.example", "api": "anthropic-messages", "models": [{ "id": "claude-sonnet-4-5" }] },
        })];
        apply_ops_at(&path, &ops).unwrap();
        let doc = read_config(&path).unwrap();
        assert_eq!(
            custom_table(&doc, "claude-relay")
                .unwrap()
                .get("api")
                .unwrap()
                .as_str(),
            Some("anthropic-messages")
        );
        let view = namespace_view_at(&path, 1, &|_| false, &[]).unwrap();
        assert_eq!(
            view["value"]["providers"]["claude-relay"]["api"],
            "anthropic-messages"
        );

        // A per-field edit switches the protocol; an unset clears the stored
        // key, and the view then reads the default.
        let ops = [
            json!({ "op": "set", "path": ["providers", "claude-relay", "api"], "value": "google-gemini" }),
        ];
        apply_ops_at(&path, &ops).unwrap();
        let doc = read_config(&path).unwrap();
        assert_eq!(
            custom_table(&doc, "claude-relay")
                .unwrap()
                .get("api")
                .unwrap()
                .as_str(),
            Some("google-gemini")
        );
        let ops = [json!({ "op": "unset", "path": ["providers", "claude-relay", "api"] })];
        apply_ops_at(&path, &ops).unwrap();
        let doc = read_config(&path).unwrap();
        assert!(
            custom_table(&doc, "claude-relay")
                .unwrap()
                .get("api")
                .is_none()
        );
        let view = namespace_view_at(&path, 2, &|_| false, &[]).unwrap();
        assert_eq!(
            view["value"]["providers"]["claude-relay"]["api"],
            "openai-completions"
        );

        let before = std::fs::read_to_string(&path).unwrap();
        let ops =
            [json!({ "op": "set", "path": ["providers", "claude-relay", "api"], "value": "grpc" })];
        let err = apply_ops_at(&path, &ops).unwrap_err();
        assert!(
            err.contains("google-gemini"),
            "the refusal names the choices: {err}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn envelope_carries_the_protocol_probe_path() {
        let envelope: Value = serde_json::from_str(SCHEMA).unwrap();
        let protocols = node_at(&envelope, &["providers", "probe", "api"]).unwrap();
        assert_eq!(protocols["type"], "union");
        let choices: Vec<&str> = protocols["list"]
            .as_array()
            .unwrap()
            .iter()
            .map(|uid| envelope["refs"][uid.to_string()]["value"].as_str().unwrap())
            .collect();
        assert_eq!(
            choices,
            vec![
                "openai-completions",
                "openai-responses",
                "anthropic-messages",
                "google-gemini"
            ]
        );
        // The reasoning-efforts probe finds no node, so the page hides the
        // per-model reasoning column (CodeSmith configures none).
        let levels = node_at(
            &envelope,
            &["providers", "probe", "models", "0", "reasoningEfforts"],
        );
        assert!(levels.is_none());
    }

    #[test]
    fn namespace_view_serves_configured_routes_only() {
        let path = temp_config("view");
        std::fs::write(
            &path,
            r#"
main_model = "auto"

[providers.openai]
base_url = "https://gateway.example/v1"
model = "gpt-custom"
display_model = "GPT Custom"
context_window = 200000

[providers.openrouter]
api_key = "sk-inline"

[providers.ollama]
# self-hosted: configured, but the profile names no credential reference.
base_url = "http://localhost:11434/v1"

[[providers.custom]]
id = "acme-gateway"
base_url = "https://acme.example/v1"
model = "acme-1"
display_name = "Acme"
"#,
        )
        .unwrap();
        let view = namespace_view_at(&path, 3, &|_| true, &[]).unwrap();
        assert_eq!(view["ns"], NS);
        assert_eq!(view["revision"], 3);
        assert_eq!(view["base"], json!({ "providers": {} }));
        let providers = view["value"]["providers"].as_object().unwrap();
        assert_eq!(providers.len(), 4, "unconfigured builtins stay dormant");
        let openai = &providers["openai"];
        assert_eq!(openai["apiKeyEnv"], "OPENAI_API_KEY");
        assert_eq!(openai["baseURL"], "https://gateway.example/v1");
        assert_eq!(
            openai["models"],
            json!([{ "id": "gpt-custom", "name": "GPT Custom", "contextWindow": 200000 }])
        );
        let openrouter = &providers["openrouter"];
        assert_eq!(openrouter["apiKeyEnv"], "OPENROUTER_API_KEY");
        assert!(openrouter.get("baseURL").is_none());
        assert_eq!(openrouter["models"], json!([]));
        // Self-hosted: no credential reference, the row asks for no key.
        let ollama = &providers["ollama"];
        assert!(ollama.get("apiKeyEnv").is_none());
        let acme = &providers["acme-gateway"];
        assert_eq!(acme["apiKeyEnv"], "ACME_GATEWAY_API_KEY");
        assert_eq!(acme["displayName"], "Acme");
        assert_eq!(acme["api"], "openai-completions");
        assert_eq!(acme["models"], json!([{ "id": "acme-1" }]));
        // Every configured route is user-layer (removable).
        assert_eq!(view["user"]["providers"].as_object().unwrap().len(), 4);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn custom_routes_name_a_credential_only_when_one_exists() {
        let path = temp_config("custom-keys");
        std::fs::write(
            &path,
            r#"
[[providers.custom]]
id = "keyless"
base_url = "http://localhost:8080/v1"
model = "local"

[[providers.custom]]
id = "inline-keyed"
base_url = "https://inline.example/v1"
api_key = "sk-inline"

[[providers.custom]]
id = "stored-keyed"
base_url = "https://stored.example/v1"
"#,
        )
        .unwrap();
        // The store/environment probe answers only for the route the page
        // saved a key under; the inline key is read from config.
        let view = namespace_view_at(&path, 1, &|slot| slot == "stored-keyed", &[]).unwrap();
        let providers = view["value"]["providers"].as_object().unwrap();
        assert!(
            providers["keyless"].get("apiKeyEnv").is_none(),
            "a keyless gateway keeps its provider-native auth posture"
        );
        assert_eq!(
            providers["inline-keyed"]["apiKeyEnv"],
            "INLINE_KEYED_API_KEY"
        );
        assert_eq!(
            providers["stored-keyed"]["apiKeyEnv"],
            "STORED_KEYED_API_KEY"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn inline_config_keys_are_detected_per_route() {
        let path = temp_config("inline-keys");
        std::fs::write(
            &path,
            r#"
api_key = "sk-root"
custom_provider = "selected"

[providers.openai]
api_key = "sk-openai"

[providers.moonshot]
api_key = "__KEYRING__"

[[providers.custom]]
id = "selected"
base_url = "https://selected.example/v1"

[[providers.custom]]
id = "unselected"
base_url = "https://unselected.example/v1"

[[providers.custom]]
id = "own-key"
base_url = "https://own.example/v1"
api_key = "sk-custom"
"#,
        )
        .unwrap();
        let doc = read_config(&path).unwrap();
        let root_route = ProviderKind::ALL
            .iter()
            .copied()
            .find(|kind| provider_accepts_root_api_key(*kind))
            .expect("a root-key provider exists")
            .as_str();
        assert!(
            inline_key_configured(&doc, "openai"),
            "a builtin table's key"
        );
        assert!(
            inline_key_configured(&doc, root_route),
            "the legacy root key serves its provider"
        );
        assert!(
            inline_key_configured(&doc, "selected"),
            "the root key serves the selected custom route"
        );
        assert!(
            !inline_key_configured(&doc, "unselected"),
            "the root key does not serve an unselected custom route"
        );
        assert!(
            inline_key_configured(&doc, "own-key"),
            "a custom entry's own key"
        );
        assert!(
            !inline_key_configured(&doc, "moonshot"),
            "the keyring sentinel is not an inline key"
        );
        assert!(
            !inline_key_configured(&doc, "ollama"),
            "no table, no root claim"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn directory_lists_builtins_then_customs() {
        let path = temp_config("directory");
        std::fs::write(
            &path,
            r#"
[[providers.custom]]
id = "acme-gateway"
base_url = "https://acme.example/v1"
display_name = "Acme"
"#,
        )
        .unwrap();
        let doc = read_config(&path).unwrap();
        let entries = directory_entries_at(&doc).unwrap();
        let rows = entries.as_array().unwrap();
        assert_eq!(rows.len(), 17, "16 builtins plus the custom entry");
        let first = ProviderKind::ALL[0];
        assert_eq!(rows[0]["provider"], first.as_str());
        assert_eq!(rows[0]["settingsNs"], NS);
        assert_eq!(
            rows[0]["settingsPath"],
            json!(["providers", first.as_str()])
        );
        assert_eq!(rows[0]["declared"], false);
        let openai = rows.iter().find(|row| row["provider"] == "openai").unwrap();
        assert_eq!(openai["defaultBaseURL"], "https://api.openai.com/v1");
        let acme = rows.last().unwrap();
        assert_eq!(acme["provider"], "acme-gateway");
        assert_eq!(acme["displayName"], "Acme");
        assert_eq!(acme["declared"], true);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn create_custom_route_then_edit_fields_preserving_foreign_config() {
        let path = temp_config("mutate");
        std::fs::write(
            &path,
            "# hand-written comment\n[providers.moonshot]\napi_key = \"sk-keep\"\n\n[sandbox]\nenabled = true\n",
        )
        .unwrap();
        let ops = [json!({
            "op": "set", "path": ["providers", "acme-gateway"],
            "value": {
                "displayName": "Acme",
                "apiKeyEnv": "ACME_GATEWAY_API_KEY",
                "api": "openai-completions",
                "baseURL": "https://acme.example/v1",
                "models": [{ "id": "acme-1", "name": "Acme One", "contextWindow": 131072, "input": ["text", "image"] }],
            },
        })];
        apply_ops_at(&path, &ops).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# hand-written comment"), "comments survive");
        assert!(text.contains("[sandbox]"), "foreign tables survive");
        assert!(text.contains("sk-keep"), "other providers survive");
        let doc = read_config(&path).unwrap();
        let acme = custom_table(&doc, "acme-gateway").unwrap();
        assert_eq!(acme.get("id").unwrap().as_str(), Some("acme-gateway"));
        assert_eq!(
            acme.get("base_url").unwrap().as_str(),
            Some("https://acme.example/v1")
        );
        assert_eq!(acme.get("display_name").unwrap().as_str(), Some("Acme"));
        assert_eq!(acme.get("model").unwrap().as_str(), Some("acme-1"));
        assert_eq!(
            acme.get("display_model").unwrap().as_str(),
            Some("Acme One")
        );
        assert_eq!(
            acme.get("context_window").unwrap().as_integer(),
            Some(131072)
        );
        assert_eq!(acme.get("vision").unwrap().as_bool(), Some(true));

        // The editor's per-field ops: retitle, clear the model override, and
        // the native-profile materialization for a dormant builtin.
        let ops = [
            json!({ "op": "set", "path": ["providers", "acme-gateway", "displayName"], "value": "Acme 2" }),
            json!({ "op": "unset", "path": ["providers", "acme-gateway", "models"] }),
            json!({ "op": "set", "path": ["providers", "vllm"], "value": {} }),
        ];
        apply_ops_at(&path, &ops).unwrap();
        let doc = read_config(&path).unwrap();
        let acme = custom_table(&doc, "acme-gateway").unwrap();
        assert_eq!(acme.get("display_name").unwrap().as_str(), Some("Acme 2"));
        assert!(acme.get("model").is_none());
        assert!(acme.get("display_model").is_none());
        assert!(builtin_table(&doc, "vllm").is_some());

        // Removal drops the custom entry and the builtin table alike.
        let ops = [
            json!({ "op": "unset", "path": ["providers", "acme-gateway"] }),
            json!({ "op": "unset", "path": ["providers", "vllm"] }),
        ];
        apply_ops_at(&path, &ops).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let doc: DocumentMut = text.parse().unwrap();
        assert!(custom_table(&doc, "acme-gateway").is_none());
        assert!(doc.get("providers").and_then(|p| p.get("vllm")).is_none());
        assert!(
            text.contains("sk-keep"),
            "the untouched provider still stands"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The Models page's second row is the point of the catalog: the whole
    /// list is handed on for `PUT /v1/models/catalog/{route}`, the first row
    /// is mirrored into config.toml as the default, and only ops that named
    /// `models` (or removed the route) imply a catalog write.
    #[test]
    fn a_models_write_mirrors_its_first_row_and_hands_the_list_on() {
        let path = temp_config("catalog-write");
        std::fs::write(&path, "").unwrap();
        let ops = [json!({
            "op": "set", "path": ["providers", "acme"],
            "value": {
                "baseURL": "https://acme.example/v1",
                "models": [
                    { "id": "acme-1", "name": "Acme One", "contextWindow": 131072, "input": ["text", "image"] },
                    { "id": "acme-2", "input": ["text"] },
                ],
            },
        })];
        let writes = apply_ops_at(&path, &ops).unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].route, "acme");
        let ids: Vec<&str> = writes[0]
            .rows
            .iter()
            .map(|row| row.model_id.as_str())
            .collect();
        assert_eq!(ids, vec!["acme-1", "acme-2"]);
        assert_eq!(writes[0].rows[0].display_name.as_deref(), Some("Acme One"));
        assert_eq!(writes[0].rows[0].context_window, Some(131072));
        assert!(writes[0].rows[0].vision);
        assert!(!writes[0].rows[1].vision);
        assert!(writes[0].rows[1].context_window.is_none());
        let doc = read_config(&path).unwrap();
        let acme = custom_table(&doc, "acme").unwrap();
        assert_eq!(acme.get("model").unwrap().as_str(), Some("acme-1"));
        assert_eq!(
            acme.get("display_model").unwrap().as_str(),
            Some("Acme One")
        );
        assert_eq!(
            acme.get("context_window").unwrap().as_integer(),
            Some(131072)
        );
        assert_eq!(acme.get("vision").unwrap().as_bool(), Some(true));

        // A per-field models write hands the new list on.
        let ops = [
            json!({ "op": "set", "path": ["providers", "acme", "models"], "value": [{ "id": "acme-2" }] }),
        ];
        let writes = apply_ops_at(&path, &ops).unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].rows.len(), 1);
        let doc = read_config(&path).unwrap();
        assert_eq!(
            custom_table(&doc, "acme")
                .unwrap()
                .get("model")
                .unwrap()
                .as_str(),
            Some("acme-2")
        );

        // A whole-profile set without `models` (a dormant builtin's
        // materialization) implies no catalog write; an unset hands an empty
        // one and clears the mirror with the list.
        let ops = [
            json!({ "op": "set", "path": ["providers", "vllm"], "value": {} }),
            json!({ "op": "unset", "path": ["providers", "acme", "models"] }),
        ];
        let writes = apply_ops_at(&path, &ops).unwrap();
        assert_eq!(
            writes.len(),
            1,
            "only the models unset hands a catalog write"
        );
        assert_eq!(writes[0].route, "acme");
        assert!(writes[0].rows.is_empty());
        let doc = read_config(&path).unwrap();
        assert!(custom_table(&doc, "acme").unwrap().get("model").is_none());
        assert!(builtin_table(&doc, "vllm").is_some());

        // Removing a route takes its catalog rows with it.
        let ops = [json!({ "op": "unset", "path": ["providers", "acme"] })];
        let writes = apply_ops_at(&path, &ops).unwrap();
        assert_eq!(
            writes,
            vec![CatalogWrite {
                route: "acme".into(),
                rows: Vec::new()
            }]
        );

        // A duplicate id is refused before anything is written.
        let before = std::fs::read_to_string(&path).unwrap();
        let ops = [json!({
            "op": "set", "path": ["providers", "acme"],
            "value": { "baseURL": "https://acme.example/v1", "models": [{ "id": "x" }, { "id": " x " }] },
        })];
        let err = apply_ops_at(&path, &ops).unwrap_err();
        assert!(err.contains("twice"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The view lists a route's catalog rows, and falls back to config.toml's
    /// single model for a route the catalog does not carry.
    #[test]
    fn the_view_lists_catalog_rows_and_falls_back_to_the_configured_model() {
        let path = temp_config("catalog-view");
        std::fs::write(
            &path,
            "[providers.openai]\nmodel = \"gpt-5\"\n\n[[providers.custom]]\nid = \"acme\"\nbase_url = \"https://acme.example/v1\"\nmodel = \"acme-1\"\n",
        )
        .unwrap();
        let catalog = [
            CatalogRow {
                provider: "acme".into(),
                model_id: "acme-1".into(),
                display_name: Some("Acme One".into()),
                context_window: Some(131072),
                vision: true,
            },
            CatalogRow {
                provider: "acme".into(),
                model_id: "acme-2".into(),
                display_name: None,
                context_window: None,
                vision: false,
            },
        ];
        let view = namespace_view_at(&path, 1, &|_| true, &catalog).unwrap();
        let providers = view["value"]["providers"].as_object().unwrap();
        assert_eq!(
            providers["acme"]["models"],
            json!([
                { "id": "acme-1", "name": "Acme One", "contextWindow": 131072, "input": ["text", "image"] },
                { "id": "acme-2", "input": ["text"] },
            ])
        );
        // No catalog rows for openai: config.toml's model stands as the one row.
        assert_eq!(providers["openai"]["models"], json!([{ "id": "gpt-5" }]));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn writes_refuse_what_config_cannot_hold() {
        let path = temp_config("refuse");
        std::fs::write(&path, "").unwrap();
        // An unknown profile field.
        let ops = [json!({
            "op": "set", "path": ["providers", "acme"],
            "value": { "baseURL": "https://a.example", "thinkingBudgets": { "low": 1 } },
        })];
        let err = apply_ops_at(&path, &ops).unwrap_err();
        assert!(err.contains("thinkingBudgets"), "{err}");
        // A builtin route cannot carry the custom identity fields.
        let ops = [json!({
            "op": "set", "path": ["providers", "moonshot"], "value": { "api": "openai-completions" },
        })];
        let err = apply_ops_at(&path, &ops).unwrap_err();
        assert!(err.contains("api"), "{err}");
        // A custom creation without an endpoint.
        let ops = [json!({
            "op": "set", "path": ["providers", "acme"], "value": { "models": [{ "id": "a" }] },
        })];
        let err = apply_ops_at(&path, &ops).unwrap_err();
        assert!(err.contains("baseURL"), "{err}");
        // A row without an id.
        let ops = [json!({
            "op": "set", "path": ["providers", "acme"],
            "value": { "baseURL": "https://a.example", "models": [{ "name": "no id" }] },
        })];
        assert!(apply_ops_at(&path, &ops).is_err());
        // A maxTokens row has no config home; refused rather than dropped.
        let ops = [json!({
            "op": "set", "path": ["providers", "acme"],
            "value": { "baseURL": "https://a.example", "models": [{ "id": "a", "maxTokens": 8192 }] },
        })];
        let err = apply_ops_at(&path, &ops).unwrap_err();
        assert!(err.contains("maxTokens"), "{err}");
        assert!(
            std::fs::read_to_string(&path).unwrap().is_empty(),
            "refused writes change nothing"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
