//! Surgical `config.toml` edits: set or unset one dotted path in a
//! [`toml_edit::DocumentMut`] without disturbing comments, formatting, or
//! unknown keys. Persist with [`crate::write_config_file_private`] (atomic
//! tmp+fsync+rename, 0600). [`crate::ConfigStore::save`] renders through
//! [`doc_apply_diff`] — the loaded text with only the changed leaves edited
//! in — so every writer that persists the store keeps the file's comments
//! and extras; the plain `toml::to_string_pretty` round-trip is its fallback
//! when there is no text to preserve or the diff cannot be expressed.
//!
//! The one-way migration of the renamed model keys
//! ([`migrate_former_model_keys`]) edits the same document, so a writer
//! that persists it upgrades the file as it writes.
//!
//! Known limitations: no array-index path segments (lists are replaced
//! whole); a set through an inline-table *intermediate* is refused — only
//! a real table is descended into, and an inline table receives its own
//! leaf; the migration does not walk `[profiles.<name>]` tables (like the
//! loader's resolver).

use toml_edit::{DocumentMut, Item, Key, Table, Value};

/// Split a dotted path, rejecting the shapes this module cannot address:
/// empty segments and array indexing (`a[0]`).
fn split_path(path: &str) -> Result<Vec<&str>, String> {
    if path.is_empty() {
        return Err("empty config path".to_string());
    }
    let mut segments = Vec::new();
    for segment in path.split('.') {
        if segment.is_empty() {
            return Err(format!("empty segment in config path {path:?}"));
        }
        if segment.contains('[') || segment.contains(']') {
            return Err(format!("array indexing is not supported: {path:?}"));
        }
        segments.push(segment);
    }
    Ok(segments)
}

/// Convert a parsed `toml::Value` into its `toml_edit` counterpart so a
/// caller that already holds `toml::Value` (e.g. deserialized from an API
/// payload) can set it without a second parse.
fn to_edit_value(value: toml::Value) -> Value {
    match value {
        toml::Value::String(s) => s.into(),
        toml::Value::Integer(i) => i.into(),
        toml::Value::Float(f) => f.into(),
        toml::Value::Boolean(b) => b.into(),
        toml::Value::Datetime(d) => d.into(),
        toml::Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(to_edit_value(item));
            }
            array.into()
        }
        toml::Value::Table(table) => {
            let mut inline = toml_edit::InlineTable::new();
            for (key, item) in table {
                inline.insert(&key, to_edit_value(item));
            }
            inline.into()
        }
    }
}

/// Set `path` (dotted) to `value`, creating intermediate tables as needed.
pub fn doc_set(doc: &mut DocumentMut, path: &str, value: toml::Value) -> Result<(), String> {
    let segments = split_path(path)?;
    let mut table = doc.as_table_mut();
    for (index, segment) in segments.iter().enumerate() {
        if index + 1 == segments.len() {
            // `Table::insert` re-formats an existing key, which drops the
            // comment block above its line; a surgical edit keeps that decor.
            let mut key = Key::new(*segment);
            if let Some((existing, _)) = table.get_key_value(segment) {
                key = key.with_leaf_decor(existing.leaf_decor().clone());
            }
            table.insert_formatted(&key, Item::Value(to_edit_value(value)));
            return Ok(());
        }
        let entry = table
            .entry(segment)
            .or_insert_with(|| Item::Table(Table::new()));
        match entry {
            Item::Table(nested) => table = nested,
            // The leaf sits inside an inline table (`sandbox = { mode = … }`):
            // set it there in place rather than refusing the path. Deeper
            // hops through one are still refused.
            Item::Value(Value::InlineTable(inline)) if index + 2 == segments.len() => {
                inline.insert(segments[index + 1].to_string(), to_edit_value(value));
                return Ok(());
            }
            Item::Value(Value::InlineTable(_)) => {
                return Err(format!(
                    "config path {path:?}: segment {segment:?} is an inline value, not a table"
                ));
            }
            other => {
                return Err(format!(
                    "config path {path:?}: segment {segment:?} is a {}, not a table",
                    other.type_name()
                ));
            }
        }
    }
    unreachable!("split_path rejects empty segment lists")
}

/// Apply the leaf-level difference between two typed configs — each
/// serialized to a `toml::Value` — to the document: a leaf whose value
/// changed, or that is new, is set; a leaf the new config no longer has is
/// unset. Tables on both sides are walked; arrays and inline tables are
/// leaves, replaced whole. A key the two sides agree on is not touched, so
/// its comment and formatting survive — this is what lets `ConfigStore`
/// persist a `config set` without rewriting the rest of the file.
pub fn doc_apply_diff(
    doc: &mut DocumentMut,
    old: &toml::Value,
    new: &toml::Value,
) -> Result<(), String> {
    let (toml::Value::Table(old), toml::Value::Table(new)) = (old, new) else {
        return Err("config diff needs a table on both sides".to_string());
    };
    let Ok(defaults) = toml::Value::try_from(crate::ConfigToml::default()) else {
        return Err("config defaults do not serialize".to_string());
    };
    diff_table(doc, "", old, new, Some(&defaults))
}

/// [`doc_apply_diff`] over one table: sub-tables present on both sides are
/// descended into first, then changed and new leaves are set, then leaves
/// the new config dropped are unset (a dropped sub-table leaves as a
/// whole; `doc_unset` folds a parent its last leaf just left). A key the
/// file never spelled that still equals the typed default — the empty
/// `[providers.X.http_headers]` tables a `ConfigToml` serializes — is not
/// a change; writing it would litter the user's file with empty tables.
fn diff_table(
    doc: &mut DocumentMut,
    prefix: &str,
    old: &toml::Table,
    new: &toml::Table,
    defaults: Option<&toml::Value>,
) -> Result<(), String> {
    let path_of = |key: &str| {
        if prefix.is_empty() {
            key.to_string()
        } else {
            format!("{prefix}.{key}")
        }
    };
    let default_child = |key: &str| defaults.and_then(|value| value.get(key));
    for (key, old_item) in old {
        if let (toml::Value::Table(old_child), Some(toml::Value::Table(new_child))) =
            (old_item, new.get(key))
        {
            diff_table(doc, &path_of(key), old_child, new_child, default_child(key))?;
        }
    }
    for (key, new_item) in new {
        match old.get(key) {
            Some(old_item) if old_item == new_item => continue,
            // Walked above.
            Some(toml::Value::Table(_)) if matches!(new_item, toml::Value::Table(_)) => continue,
            // An unspellable default: not a change.
            None if default_child(key) == Some(new_item) => continue,
            _ => doc_set(doc, &path_of(key), new_item.clone())?,
        }
    }
    for key in old.keys().filter(|key| !new.contains_key(*key)) {
        doc_unset(doc, &path_of(key))?;
    }
    Ok(())
}

/// Remove the leaf at `path`. Returns `Ok(false)` when the key is absent.
/// Tables left empty by the removal are collapsed to implicit so no stray
/// `[section]` headers linger in the rendered document.
pub fn doc_unset(doc: &mut DocumentMut, path: &str) -> Result<bool, String> {
    let segments = split_path(path)?;
    let mut table = doc.as_table_mut();
    for (index, segment) in segments.iter().enumerate() {
        if index + 1 == segments.len() {
            let removed = table.remove(segment).is_some();
            if removed {
                collapse_emptied_tables(doc, &segments[..segments.len() - 1]);
            }
            return Ok(removed);
        }
        match table.get_mut(segment) {
            Some(Item::Table(nested)) => table = nested,
            Some(Item::Value(Value::InlineTable(inline))) => {
                if index + 2 == segments.len() {
                    return Ok(inline.remove(segments[index + 1]).is_some());
                }
                return Ok(false);
            }
            _ => return Ok(false),
        }
    }
    unreachable!("split_path rejects empty segment lists")
}

/// After removing a leaf, walk back up the path marking tables that became
/// key-less as implicit — toml_edit then omits their headers on render.
/// The walk continues past the parent: tables a dotted `doc_set` created
/// above the leaf are explicit, so an emptied `[sandbox.network]` would
/// otherwise leave `[sandbox]` rendered with nothing in it.
fn collapse_emptied_tables(doc: &mut DocumentMut, parents: &[&str]) {
    for depth in (1..=parents.len()).rev() {
        let Some(table) = table_at(doc, &parents[..depth]) else {
            return;
        };
        // No key-values of its own, and nothing but tables already folded.
        let folded = table.get_values().is_empty()
            && table
                .iter()
                .all(|(_, item)| matches!(item, Item::Table(nested) if nested.is_implicit()));
        if !folded {
            return;
        }
        table.set_implicit(true);
    }
}

/// One-way compatibility migration for the renamed model keys
/// (`crate::FORMER_MODEL_KEYS`): a key still under its former name alone
/// is renamed to the current one — the value, its trailing comment and the
/// comment block above the key travel with it; only its position moves to
/// the end of its table's keys. Returns one log-ready line per rename.
/// Idempotent. A table naming both spellings is left as is: that pair is
/// [`crate::resolve_former_model_keys`]'s (current wins) and is resolved
/// before this runs.
pub fn migrate_former_model_keys(doc: &mut DocumentMut) -> Vec<String> {
    let mut renamed = Vec::new();
    for &(table, former, current) in crate::FORMER_MODEL_KEYS {
        let target = if table.is_empty() {
            Some(doc.as_table_mut())
        } else {
            doc.get_mut(table).and_then(Item::as_table_mut)
        };
        let Some(target) = target else {
            continue;
        };
        if !target.contains_key(former) || target.contains_key(current) {
            continue;
        }
        let Some((old, item)) = target.remove_entry(former) else {
            continue;
        };
        let key = Key::new(current).with_leaf_decor(old.leaf_decor().clone());
        target.insert_formatted(&key, item);
        let (at, sep) = if table.is_empty() {
            ("", "")
        } else {
            (table, ".")
        };
        renamed.push(format!(
            "config.toml: `{at}{sep}{former}` is `{at}{sep}{current}`'s former name — renamed in place"
        ));
    }
    renamed
}

/// The table at `path`, when every segment names a table.
fn table_at<'a>(doc: &'a mut DocumentMut, path: &[&str]) -> Option<&'a mut Table> {
    let mut table = doc.as_table_mut();
    for segment in path {
        match table.get_mut(segment) {
            Some(Item::Table(nested)) => table = nested,
            _ => return None,
        }
    }
    Some(table)
}

#[cfg(test)]
mod tests {
    use super::*;
    // Only the unix-only permission test below writes through the helper.
    #[cfg(unix)]
    use crate::write_config_file_private;

    fn doc(source: &str) -> DocumentMut {
        source.parse::<DocumentMut>().expect("test fixture parses")
    }

    #[test]
    fn set_preserves_comments_and_unknown_tables() {
        let mut doc = doc("# leading comment\nmodel = \"deepseek-chat\"\n\n[mystery]\nkey = 1\n");
        doc_set(
            &mut doc,
            "sandbox.filesystem.mode",
            "workspace-write".into(),
        )
        .expect("set succeeds");
        let rendered = doc.to_string();
        assert!(rendered.contains("# leading comment"));
        assert!(rendered.contains("[mystery]"));
        assert!(rendered.contains("mode = \"workspace-write\""));
        // Round-trips through the typed schema: unknown table rides extras.
        let parsed: crate::ConfigToml = toml::from_str(&rendered).expect("round-trip parses");
        assert_eq!(parsed.model.as_deref(), Some("deepseek-chat"));
    }

    /// A value change keeps the comment block above the edited key —
    /// `Table::insert` re-formats the key and drops it.
    #[test]
    fn set_keeps_the_comment_above_an_edited_key() {
        let mut doc = doc("# Main model\nmain_model = \"a\"\n");
        doc_set(&mut doc, "main_model", "b".into()).expect("set succeeds");
        assert_eq!(doc.to_string(), "# Main model\nmain_model = \"b\"\n");
    }

    #[test]
    fn set_then_unset_leaves_no_trace() {
        let source = "# tools comment\n[tools]\nalways_load = [\"read\"]\n";
        let mut doc = doc(source);
        doc_set(&mut doc, "tools.progressive_disclosure", true.into()).expect("set succeeds");
        assert!(doc_unset(&mut doc, "tools.progressive_disclosure").expect("unset succeeds"));
        assert!(!doc_unset(&mut doc, "tools.progressive_disclosure").expect("second unset"));
        let rendered = doc.to_string();
        assert!(rendered.contains("# tools comment"));
        assert!(rendered.contains("always_load"));
        assert!(!rendered.contains("progressive_disclosure"));
    }

    #[test]
    fn unset_collapses_emptied_table_headers() {
        let mut doc = doc("[sandbox]\nfilesystem = { mode = \"read-only\" }\n");
        // Dotted set materializes a real table; removing its only leaf must
        // not leave an empty `[sandbox.filesystem]` header behind.
        doc_set(&mut doc, "sandbox.network.enabled", true.into()).expect("set succeeds");
        assert!(doc_unset(&mut doc, "sandbox.network.enabled").expect("unset succeeds"));
        assert!(!doc.to_string().contains("[sandbox.network]"));
    }

    /// A depth-3 key: `doc_set` creates both tables explicitly, so
    /// folding only the immediate parent left an empty `[sandbox]` behind.
    #[test]
    fn unset_collapses_the_ancestors_a_dotted_set_created() {
        let mut doc = doc("");
        doc_set(&mut doc, "sandbox.network.enabled", true.into()).expect("set succeeds");
        assert!(doc_unset(&mut doc, "sandbox.network.enabled").expect("unset succeeds"));
        let rendered = doc.to_string();
        assert!(!rendered.contains("[sandbox"), "{rendered:?}");
    }

    /// A set whose last hop lands inside an inline table edits it in
    /// place; one that would pass *through* it is still refused.
    #[test]
    fn set_edits_a_leaf_inside_an_inline_table() {
        let mut doc = doc("[sandbox]\nfilesystem = { mode = \"read-only\" }\n");
        doc_set(
            &mut doc,
            "sandbox.filesystem.mode",
            "workspace-write".into(),
        )
        .expect("set succeeds");
        let rendered = doc.to_string();
        assert!(
            rendered.contains("filesystem = { mode = \"workspace-write\" }"),
            "{rendered}"
        );
        assert!(doc_set(&mut doc, "sandbox.filesystem.mode.deeper", true.into()).is_err());
    }

    /// The diff a `ConfigStore::save` applies: only the changed leaf moves
    /// (its comment above survives; a value's own trailing decor is the one
    /// thing `doc_set` does not carry), an unknown table and an untouched
    /// sibling keep their text, a dropped leaf leaves its table, and a
    /// default the file never spelled is not written in.
    #[test]
    fn diff_touches_only_what_changed() {
        let mut doc = doc(
            "# keep me\nlog_level = \"info\"\nprovider = \"deepseek\"\n\n[extra]\nunknown = 1\n\n[sandbox]\nnetwork = { enabled = false }\n",
        );
        let old: toml::Value = toml::from_str(doc.to_string().as_str()).expect("parses");
        let mut new = old.clone();
        let table = new.as_table_mut().expect("table");
        table.insert("log_level".into(), "debug".into());
        // A typed default the file never spelled: empty, nothing to write.
        table.insert(
            "http_headers".into(),
            toml::Value::Table(toml::Table::new()),
        );
        table
            .get_mut("sandbox")
            .expect("sandbox")
            .as_table_mut()
            .expect("table")
            .get_mut("network")
            .expect("network")
            .as_table_mut()
            .expect("table")
            .insert("enabled".into(), true.into());
        table.remove("provider");
        doc_apply_diff(&mut doc, &old, &new).expect("diff applies");
        let rendered = doc.to_string();
        assert!(
            rendered.starts_with("# keep me\nlog_level = \"debug\"\n"),
            "{rendered}"
        );
        assert!(rendered.contains("[extra]\nunknown = 1"), "{rendered}");
        assert!(
            rendered.contains("network = { enabled = true }"),
            "{rendered}"
        );
        assert!(!rendered.contains("provider"), "{rendered}");
        assert!(!rendered.contains("http_headers"), "{rendered}");
        // What the file says is the diff, minus the unspellable default.
        let back: toml::Value = toml::from_str(&rendered).expect("round-trips");
        new.as_table_mut().expect("table").remove("http_headers");
        assert_eq!(&back, &new, "the rendered file says what the diff meant");
    }

    #[test]
    fn rejects_unaddressable_paths() {
        let mut doc = doc("model = \"x\"\n");
        assert!(doc_set(&mut doc, "", "y".into()).is_err());
        assert!(doc_set(&mut doc, "a[0]", "y".into()).is_err());
        assert!(doc_set(&mut doc, "a..b", "y".into()).is_err());
        // Scalar intermediate: cannot descend into `model`.
        assert!(doc_set(&mut doc, "model.nested", "y".into()).is_err());
        assert!(doc_unset(&mut doc, "").is_err());
    }

    #[test]
    fn set_accepts_composite_values() {
        let mut doc = doc("");
        let mut headers = toml::Table::new();
        headers.insert("x-header".to_string(), toml::Value::String("v".into()));
        doc_set(&mut doc, "http_headers", headers.into()).expect("map set succeeds");
        doc_set(
            &mut doc,
            "tools.always_load",
            toml::Value::Array(vec!["a".into(), "b".into()]),
        )
        .expect("list set succeeds");
        let parsed: crate::ConfigToml = toml::from_str(&doc.to_string()).expect("parses");
        assert_eq!(
            parsed.http_headers.get("x-header").map(String::as_str),
            Some("v")
        );
        assert_eq!(parsed.tools.expect("tools").always_load, vec!["a", "b"]);
    }

    /// The migration renames a former-named model key alone, in place —
    /// value, trailing comment and the comment block above it kept — and a
    /// second run is a no-op. The pair is the resolver's, not this one's.
    #[test]
    fn former_model_keys_migrate_in_place_once() {
        let mut doc = doc(
            "# Main model\ndefault_text_model = \"deepseek-v4-pro\" # trailing\n\
             provider = \"deepseek\"\n\
             [subagents]\n\
             default_model = \"deepseek-v4-flash\"\n",
        );
        let renamed = migrate_former_model_keys(&mut doc);
        assert_eq!(renamed.len(), 2, "{renamed:?}");
        assert!(renamed[0].contains("`default_text_model`"));
        assert!(renamed[1].contains("`subagents.default_model`"));
        let rendered = doc.to_string();
        assert!(
            rendered.contains("# Main model\nmain_model = \"deepseek-v4-pro\" # trailing\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("worker_model = \"deepseek-v4-flash\""),
            "{rendered}"
        );
        assert!(!rendered.contains("default_text_model"), "{rendered}");
        assert!(!rendered.contains("default_model"), "{rendered}");
        let parsed: crate::ConfigToml = toml::from_str(&rendered).expect("parses");
        assert_eq!(parsed.main_model.as_deref(), Some("deepseek-v4-pro"));
        // Idempotent; the pair stays the resolver's.
        assert!(migrate_former_model_keys(&mut doc).is_empty());
        let mut pair: DocumentMut = "main_model = \"a\"\ndefault_text_model = \"b\"\n"
            .parse()
            .expect("pair parses");
        assert!(migrate_former_model_keys(&mut pair).is_empty());
        assert!(pair.to_string().contains("default_text_model"));
    }

    #[cfg(unix)]
    #[test]
    fn write_via_private_helper_is_atomic_and_private() {
        let mut doc = doc("# keep me\nmodel = \"m\"\n");
        doc_set(&mut doc, "log_level", "debug".into()).expect("set succeeds");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        write_config_file_private(&path, &doc.to_string()).expect("write succeeds");
        let text = std::fs::read_to_string(&path).expect("read back");
        assert!(text.contains("# keep me"));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
