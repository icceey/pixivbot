use super::{ImageSize, MultiDelivery};
use anyhow::{anyhow, bail, Context, Result};
use config::{Map, Value, ValueKind};
use toml_edit::{Array, DocumentMut, Item, Table};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegacyValueKind {
    ImageSize,
    U64,
    U32,
    U16,
    U8,
    String,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DirectKeyMapping {
    pub old_section: &'static str,
    pub old_key: &'static str,
    pub new_section: &'static str,
    pub new_key: &'static str,
    pub kind: LegacyValueKind,
}

impl DirectKeyMapping {
    pub fn old_path(&self) -> String {
        format!("{}.{}", self.old_section, self.old_key)
    }

    pub fn new_path(&self) -> String {
        format!("{}.{}", self.new_section, self.new_key)
    }

    pub fn old_env(&self) -> String {
        format!(
            "PIX__{}__{}",
            self.old_section.to_ascii_uppercase(),
            self.old_key.to_ascii_uppercase()
        )
    }

    pub fn new_env(&self) -> String {
        format!(
            "PIX__{}__{}",
            self.new_section.to_ascii_uppercase(),
            self.new_key.to_ascii_uppercase()
        )
    }
}

pub(crate) const DIRECT_KEY_MAPPINGS: &[DirectKeyMapping] = &[
    DirectKeyMapping {
        old_section: "content",
        old_key: "image_size",
        new_section: "pixiv",
        new_key: "image_size",
        kind: LegacyValueKind::ImageSize,
    },
    DirectKeyMapping {
        old_section: "scheduler",
        old_key: "min_task_interval_sec",
        new_section: "pixiv",
        new_key: "min_interval_sec",
        kind: LegacyValueKind::U64,
    },
    DirectKeyMapping {
        old_section: "scheduler",
        old_key: "max_task_interval_sec",
        new_section: "pixiv",
        new_key: "max_interval_sec",
        kind: LegacyValueKind::U64,
    },
    DirectKeyMapping {
        old_section: "scheduler",
        old_key: "ranking_execution_time",
        new_section: "pixiv",
        new_key: "ranking_execution_time",
        kind: LegacyValueKind::String,
    },
    DirectKeyMapping {
        old_section: "scheduler",
        old_key: "author_name_update_time",
        new_section: "pixiv",
        new_key: "author_name_update_time",
        kind: LegacyValueKind::String,
    },
    DirectKeyMapping {
        old_section: "scheduler",
        old_key: "pixiv_tag_window_days",
        new_section: "pixiv",
        new_key: "tag_window_days",
        kind: LegacyValueKind::U16,
    },
    DirectKeyMapping {
        old_section: "scheduler",
        old_key: "pixiv_tag_scan_target_hours",
        new_section: "pixiv",
        new_key: "tag_scan_target_hours",
        kind: LegacyValueKind::U16,
    },
    DirectKeyMapping {
        old_section: "scheduler",
        old_key: "pixiv_tag_scan_pages",
        new_section: "pixiv",
        new_key: "tag_scan_pages",
        kind: LegacyValueKind::U32,
    },
    DirectKeyMapping {
        old_section: "scheduler",
        old_key: "pixiv_tag_scan_min_interval_minutes",
        new_section: "pixiv",
        new_key: "tag_scan_min_interval_minutes",
        kind: LegacyValueKind::U16,
    },
    DirectKeyMapping {
        old_section: "scheduler",
        old_key: "pixiv_tag_scan_max_interval_minutes",
        new_section: "pixiv",
        new_key: "tag_scan_max_interval_minutes",
        kind: LegacyValueKind::U16,
    },
    DirectKeyMapping {
        old_section: "scheduler",
        old_key: "collection_max_retry_count",
        new_section: "scheduler",
        new_key: "export_max_retry_count",
        kind: LegacyValueKind::U8,
    },
    DirectKeyMapping {
        old_section: "ehentai",
        old_key: "telegraph_access_token",
        new_section: "telegraph",
        new_key: "access_token",
        kind: LegacyValueKind::String,
    },
];

pub(crate) const REMOVED_DOWNLOAD_THRESHOLD_OLD: &str = "content.download_original_threshold";
pub(crate) const REMOVED_DOWNLOAD_THRESHOLD_ENV: &str = "PIX__CONTENT__DOWNLOAD_ORIGINAL_THRESHOLD";

#[derive(Debug, Default)]
pub(crate) struct MigrationReport {
    pub migrated: Vec<(String, String)>,
    pub removed: Vec<String>,
    pub added: Vec<String>,
    pub warnings: Vec<String>,
}

impl MigrationReport {
    pub fn has_changes(&self) -> bool {
        !self.migrated.is_empty() || !self.removed.is_empty() || !self.added.is_empty()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedValue {
    ImageSize(ImageSize),
    U64(u64),
    U32(u32),
    U16(u16),
    U8(u8),
    String(String),
}

fn parse_image_size(value: &str) -> Result<ImageSize> {
    match value {
        "original" => Ok(ImageSize::Original),
        "large" => Ok(ImageSize::Large),
        "medium" => Ok(ImageSize::Medium),
        "square_medium" | "squaremedium" => Ok(ImageSize::SquareMedium),
        _ => bail!(
            "invalid image_size '{}'; expected one of original, large, medium, square_medium",
            value
        ),
    }
}

fn parse_config_value(value: &Value, kind: LegacyValueKind, key: &str) -> Result<ParsedValue> {
    match kind {
        LegacyValueKind::ImageSize => {
            let s = value
                .clone()
                .into_string()
                .with_context(|| format!("Invalid string value for '{key}'"))?;
            Ok(ParsedValue::ImageSize(parse_image_size(&s)?))
        }
        LegacyValueKind::U64 => {
            let n = value
                .clone()
                .into_uint()
                .with_context(|| format!("Invalid unsigned integer value for '{key}'"))?;
            Ok(ParsedValue::U64(n))
        }
        LegacyValueKind::U32 => {
            let n = value
                .clone()
                .into_uint()
                .with_context(|| format!("Invalid unsigned integer value for '{key}'"))?;
            let n =
                u32::try_from(n).with_context(|| format!("Value for '{key}' exceeds u32 range"))?;
            Ok(ParsedValue::U32(n))
        }
        LegacyValueKind::U16 => {
            let n = value
                .clone()
                .into_uint()
                .with_context(|| format!("Invalid unsigned integer value for '{key}'"))?;
            let n =
                u16::try_from(n).with_context(|| format!("Value for '{key}' exceeds u16 range"))?;
            Ok(ParsedValue::U16(n))
        }
        LegacyValueKind::U8 => {
            let n = value
                .clone()
                .into_uint()
                .with_context(|| format!("Invalid unsigned integer value for '{key}'"))?;
            let n =
                u8::try_from(n).with_context(|| format!("Value for '{key}' exceeds u8 range"))?;
            Ok(ParsedValue::U8(n))
        }
        LegacyValueKind::String => {
            let s = value
                .clone()
                .into_string()
                .with_context(|| format!("Invalid string value for '{key}'"))?;
            Ok(ParsedValue::String(s))
        }
    }
}

fn parse_toml_item(item: &Item, kind: LegacyValueKind, key: &str) -> Result<ParsedValue> {
    let val = item
        .as_value()
        .ok_or_else(|| anyhow!("Expected a scalar value for '{key}'"))?;
    match kind {
        LegacyValueKind::ImageSize => {
            let s = val
                .as_str()
                .ok_or_else(|| anyhow!("Expected a string value for '{key}'"))?;
            Ok(ParsedValue::ImageSize(parse_image_size(s)?))
        }
        LegacyValueKind::U64 => {
            let n = val
                .as_integer()
                .ok_or_else(|| anyhow!("Expected an integer value for '{key}'"))?;
            let n = u64::try_from(n)
                .with_context(|| format!("Value for '{key}' must be a non-negative integer"))?;
            Ok(ParsedValue::U64(n))
        }
        LegacyValueKind::U32 => {
            let n = val
                .as_integer()
                .ok_or_else(|| anyhow!("Expected an integer value for '{key}'"))?;
            let n = u32::try_from(n)
                .with_context(|| format!("Value for '{key}' must be in u32 range"))?;
            Ok(ParsedValue::U32(n))
        }
        LegacyValueKind::U16 => {
            let n = val
                .as_integer()
                .ok_or_else(|| anyhow!("Expected an integer value for '{key}'"))?;
            let n = u16::try_from(n)
                .with_context(|| format!("Value for '{key}' must be in u16 range"))?;
            Ok(ParsedValue::U16(n))
        }
        LegacyValueKind::U8 => {
            let n = val
                .as_integer()
                .ok_or_else(|| anyhow!("Expected an integer value for '{key}'"))?;
            let n = u8::try_from(n)
                .with_context(|| format!("Value for '{key}' must be in u8 range"))?;
            Ok(ParsedValue::U8(n))
        }
        LegacyValueKind::String => {
            let s = val
                .as_str()
                .ok_or_else(|| anyhow!("Expected a string value for '{key}'"))?;
            Ok(ParsedValue::String(s.to_string()))
        }
    }
}

fn implied_legacy_eh_multi(
    send_archive: Option<bool>,
    upload_telegraph: Option<bool>,
) -> Vec<MultiDelivery> {
    let send = send_archive.unwrap_or(true);
    let upload = upload_telegraph.unwrap_or(false);
    let mut multi = Vec::new();
    if send {
        multi.push(MultiDelivery::Zip);
    }
    if upload {
        multi.push(MultiDelivery::Telegraph);
    }
    multi
}

fn same_multi_delivery_set(a: &[MultiDelivery], b: &[MultiDelivery]) -> bool {
    a.iter().all(|item| b.contains(item)) && b.iter().all(|item| a.contains(item))
}

fn should_enable_telegraph_auto_create(
    legacy_upload_telegraph: Option<bool>,
    has_telegraph_access_token: bool,
    has_explicit_auto_create_account: bool,
    has_legacy_eh_telegraph_token: bool,
) -> bool {
    legacy_upload_telegraph == Some(true)
        && !has_telegraph_access_token
        && !has_explicit_auto_create_account
        && !has_legacy_eh_telegraph_token
}

fn format_multi_list(items: &[MultiDelivery]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|item| format!("\"{}\"", item.as_str()))
        .collect();
    format!("[{}]", parts.join(", "))
}

// ── In-memory config::Map translation for Config::load() ────────────────

fn get_map_key<'a>(root: &'a Map<String, Value>, section: &str, key: &str) -> Option<&'a Value> {
    let table = match &root.get(section)?.kind {
        ValueKind::Table(table) => table,
        _ => return None,
    };
    table.get(key)
}

fn remove_map_key(root: &mut Map<String, Value>, section: &str, key: &str) -> Option<Value> {
    match root.get_mut(section) {
        Some(Value {
            kind: ValueKind::Table(table),
            ..
        }) => table.remove(key),
        _ => None,
    }
}

fn set_map_key(
    root: &mut Map<String, Value>,
    section: &str,
    key: &str,
    value: Value,
) -> Result<()> {
    match root.get_mut(section) {
        Some(Value {
            kind: ValueKind::Table(table),
            ..
        }) => {
            table.insert(key.to_string(), value);
            Ok(())
        }
        Some(_) => bail!("Configuration section '[{section}]' must be a table"),
        None => {
            let mut table = Map::new();
            table.insert(key.to_string(), value);
            root.insert(
                section.to_string(),
                Value::new(None, ValueKind::Table(table)),
            );
            Ok(())
        }
    }
}

fn has_non_empty_map_string(root: &Map<String, Value>, section: &str, key: &str) -> bool {
    get_map_key(root, section, key)
        .and_then(|v| v.clone().into_string().ok())
        .is_some_and(|s| !s.trim().is_empty())
}

fn parse_config_multi_delivery(value: &Value) -> Result<Vec<MultiDelivery>> {
    let items = value
        .clone()
        .into_array()
        .context("Invalid array value for 'ehentai.default_multi'")?;
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        let s = item
            .into_string()
            .context("Invalid element in 'ehentai.default_multi'")?;
        let mode = MultiDelivery::from_config_str(&s).ok_or_else(|| {
            anyhow!(
                "Invalid delivery mode '{}' in 'ehentai.default_multi'; expected album, file, zip, or telegraph",
                s
            )
        })?;
        if !result.contains(&mode) {
            result.push(mode);
        }
    }
    Ok(result)
}

/// Translate v0.x keys in a merged `config::Map` into pure v1.0 shape in memory.
pub(crate) fn translate_config_map(root: &mut Map<String, Value>) -> Result<Vec<String>> {
    let mut warnings = Vec::new();

    // Snapshot Telegraph presence BEFORE moving ehentai.telegraph_access_token.
    let has_telegraph_access_token = has_non_empty_map_string(root, "telegraph", "access_token");
    let has_explicit_auto_create_account =
        get_map_key(root, "telegraph", "auto_create_account").is_some();
    let has_legacy_eh_telegraph_token =
        has_non_empty_map_string(root, "ehentai", "telegraph_access_token");

    for mapping in DIRECT_KEY_MAPPINGS {
        let Some(old_val) = remove_map_key(root, mapping.old_section, mapping.old_key) else {
            continue;
        };
        let old_path = mapping.old_path();
        let new_path = mapping.new_path();
        if let Some(new_val) = get_map_key(root, mapping.new_section, mapping.new_key) {
            let parsed_old = parse_config_value(&old_val, mapping.kind, &old_path)?;
            let parsed_new = parse_config_value(new_val, mapping.kind, &new_path)?;
            if parsed_old != parsed_new {
                bail!(
                    "Conflicting configuration: both legacy '{}' and v1.0 '{}' are set with different values; remove the legacy key",
                    old_path,
                    new_path
                );
            }
            warnings.push(format!(
                "Legacy config key '{}' ({}) is deprecated and duplicates '{}' ({}); ignoring legacy key",
                old_path,
                mapping.old_env(),
                new_path,
                mapping.new_env()
            ));
        } else {
            set_map_key(root, mapping.new_section, mapping.new_key, old_val)?;
            warnings.push(format!(
                "Legacy config key '{}' ({}) is deprecated; mapped in memory to '{}' ({}). Run `pixivbot migrate-config` to upgrade your config file.",
                old_path,
                mapping.old_env(),
                new_path,
                mapping.new_env()
            ));
        }
    }

    if remove_map_key(root, "content", "download_original_threshold").is_some() {
        warnings.push(format!(
            "Legacy config key '{}' ({}) has been removed and is ignored; use `/download ... out=file|zip` instead.",
            REMOVED_DOWNLOAD_THRESHOLD_OLD, REMOVED_DOWNLOAD_THRESHOLD_ENV
        ));
    }

    let legacy_send_archive = remove_map_key(root, "ehentai", "send_archive")
        .map(|v| {
            v.into_bool()
                .context("Invalid boolean value for 'ehentai.send_archive'")
        })
        .transpose()?;
    let legacy_upload_telegraph = remove_map_key(root, "ehentai", "upload_telegraph")
        .map(|v| {
            v.into_bool()
                .context("Invalid boolean value for 'ehentai.upload_telegraph'")
        })
        .transpose()?;

    if legacy_send_archive.is_some() || legacy_upload_telegraph.is_some() {
        let implied = implied_legacy_eh_multi(legacy_send_archive, legacy_upload_telegraph);
        if let Some(existing_val) = get_map_key(root, "ehentai", "default_multi") {
            let existing = parse_config_multi_delivery(existing_val)?;
            if !same_multi_delivery_set(&implied, &existing) {
                bail!(
                    "Conflicting configuration: legacy ehentai.send_archive/ehentai.upload_telegraph implies ehentai.default_multi = {}, which conflicts with configured ehentai.default_multi = {}; remove the legacy keys",
                    format_multi_list(&implied),
                    format_multi_list(&existing)
                );
            }
            warnings.push(
                "Legacy config keys 'ehentai.send_archive' / 'ehentai.upload_telegraph' are deprecated and duplicate 'ehentai.default_multi'; ignoring legacy keys."
                    .to_string(),
            );
        } else {
            if implied.is_empty() {
                bail!(
                    "Legacy ehentai.send_archive = false with ehentai.upload_telegraph = false \
                     produces an empty ehentai.default_multi; please configure ehentai.default_multi \
                     explicitly (for example [\"zip\"] or [\"telegraph\"])"
                );
            }
            let array = implied
                .iter()
                .map(|m| Value::new(None, ValueKind::String(m.as_str().to_string())))
                .collect();
            set_map_key(
                root,
                "ehentai",
                "default_multi",
                Value::new(None, ValueKind::Array(array)),
            )?;
            warnings.push(format!(
                "Legacy config keys 'ehentai.send_archive' / 'ehentai.upload_telegraph' are deprecated; mapped in memory to 'ehentai.default_multi = {}'. Run `pixivbot migrate-config` to upgrade your config file.",
                format_multi_list(&implied)
            ));
        }

        if should_enable_telegraph_auto_create(
            legacy_upload_telegraph,
            has_telegraph_access_token,
            has_explicit_auto_create_account,
            has_legacy_eh_telegraph_token,
        ) {
            set_map_key(
                root,
                "telegraph",
                "auto_create_account",
                Value::new(None, ValueKind::Boolean(true)),
            )?;
            warnings.push(
                "Legacy 'ehentai.upload_telegraph = true' without [telegraph] configuration automatically enabled 'telegraph.auto_create_account = true'; configure [telegraph].access_token or [telegraph].auto_create_account explicitly."
                    .to_string(),
            );
        }
    }

    Ok(warnings)
}

// ── Comment-preserving TOML document migration for migrate-config CLI ───

fn get_toml_key<'a>(doc: &'a DocumentMut, section: &str, key: &str) -> Option<&'a Item> {
    doc.get(section)?.as_table_like()?.get(key)
}

fn remove_toml_key(doc: &mut DocumentMut, section: &str, key: &str) -> Option<Item> {
    doc.get_mut(section)?.as_table_like_mut()?.remove(key)
}

fn ensure_toml_table<'a>(
    doc: &'a mut DocumentMut,
    section: &str,
) -> Result<&'a mut dyn toml_edit::TableLike> {
    if !doc.contains_key(section) {
        let mut table = Table::new();
        table.set_implicit(false);
        doc.insert(section, Item::Table(table));
    }
    doc.get_mut(section)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| anyhow!("Configuration section '[{section}]' must be a table"))
}

fn has_non_empty_toml_string(doc: &DocumentMut, section: &str, key: &str) -> bool {
    get_toml_key(doc, section, key)
        .and_then(Item::as_value)
        .and_then(toml_edit::Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

fn parse_toml_multi_delivery(item: &Item) -> Result<Vec<MultiDelivery>> {
    let arr = item
        .as_value()
        .and_then(toml_edit::Value::as_array)
        .ok_or_else(|| anyhow!("Expected an array value for 'ehentai.default_multi'"))?;
    let mut result = Vec::with_capacity(arr.len());
    for elem in arr.iter() {
        let s = elem
            .as_str()
            .ok_or_else(|| anyhow!("Expected string elements in 'ehentai.default_multi'"))?;
        let mode = MultiDelivery::from_config_str(s).ok_or_else(|| {
            anyhow!(
                "Invalid delivery mode '{}' in 'ehentai.default_multi'; expected album, file, zip, or telegraph",
                s
            )
        })?;
        if !result.contains(&mode) {
            result.push(mode);
        }
    }
    Ok(result)
}

/// Migrate a parsed TOML document from v0.x keys to pure v1.0 keys in place,
/// preserving comments, ordering, and untouched secrets/tables.
pub(crate) fn migrate_toml_document(doc: &mut DocumentMut) -> Result<MigrationReport> {
    let mut report = MigrationReport::default();

    let has_telegraph_access_token = has_non_empty_toml_string(doc, "telegraph", "access_token");
    let has_explicit_auto_create_account =
        get_toml_key(doc, "telegraph", "auto_create_account").is_some();
    let has_legacy_eh_telegraph_token =
        has_non_empty_toml_string(doc, "ehentai", "telegraph_access_token");

    let mut removed_from_content = false;
    let mut removed_from_scheduler = false;

    for mapping in DIRECT_KEY_MAPPINGS {
        let Some(old_item) = remove_toml_key(doc, mapping.old_section, mapping.old_key) else {
            continue;
        };
        if mapping.old_section == "content" {
            removed_from_content = true;
        } else if mapping.old_section == "scheduler" {
            removed_from_scheduler = true;
        }
        let old_path = mapping.old_path();
        let new_path = mapping.new_path();
        if let Some(new_item) = get_toml_key(doc, mapping.new_section, mapping.new_key) {
            let parsed_old = parse_toml_item(&old_item, mapping.kind, &old_path)?;
            let parsed_new = parse_toml_item(new_item, mapping.kind, &new_path)?;
            if parsed_old != parsed_new {
                bail!(
                    "Conflicting configuration: both legacy '{}' and v1.0 '{}' are set with different values; resolve the conflict before migrating",
                    old_path,
                    new_path
                );
            }
            report
                .removed
                .push(format!("{old_path} (duplicated existing {new_path})"));
        } else {
            // Validate value type before moving.
            let _ = parse_toml_item(&old_item, mapping.kind, &old_path)?;
            let target = ensure_toml_table(doc, mapping.new_section)?;
            target.insert(mapping.new_key, old_item);
            report.migrated.push((old_path, new_path));
        }
    }

    if remove_toml_key(doc, "content", "download_original_threshold").is_some() {
        removed_from_content = true;
        report.removed.push(format!(
            "{REMOVED_DOWNLOAD_THRESHOLD_OLD} (removed in v1.0; use `/download ... out=file|zip`)"
        ));
        report.warnings.push(format!(
            "Removed deprecated '{REMOVED_DOWNLOAD_THRESHOLD_OLD}'; use `/download ... out=file|zip` instead."
        ));
    }

    let legacy_send_archive = remove_toml_key(doc, "ehentai", "send_archive")
        .map(|item| {
            item.as_value()
                .and_then(toml_edit::Value::as_bool)
                .ok_or_else(|| anyhow!("Expected a boolean value for 'ehentai.send_archive'"))
        })
        .transpose()?;
    let legacy_upload_telegraph = remove_toml_key(doc, "ehentai", "upload_telegraph")
        .map(|item| {
            item.as_value()
                .and_then(toml_edit::Value::as_bool)
                .ok_or_else(|| anyhow!("Expected a boolean value for 'ehentai.upload_telegraph'"))
        })
        .transpose()?;

    if legacy_send_archive.is_some() || legacy_upload_telegraph.is_some() {
        let implied = implied_legacy_eh_multi(legacy_send_archive, legacy_upload_telegraph);
        let legacy_source_label = match (
            legacy_send_archive.is_some(),
            legacy_upload_telegraph.is_some(),
        ) {
            (true, true) => "ehentai.send_archive + ehentai.upload_telegraph",
            (true, false) => "ehentai.send_archive",
            (false, true) => "ehentai.upload_telegraph",
            (false, false) => unreachable!(),
        };

        if let Some(existing_item) = get_toml_key(doc, "ehentai", "default_multi") {
            let existing = parse_toml_multi_delivery(existing_item)?;
            if !same_multi_delivery_set(&implied, &existing) {
                bail!(
                    "Conflicting configuration: legacy {} implies ehentai.default_multi = {}, which conflicts with configured ehentai.default_multi = {}; resolve the conflict before migrating",
                    legacy_source_label,
                    format_multi_list(&implied),
                    format_multi_list(&existing)
                );
            }
            report.removed.push(format!(
                "{legacy_source_label} (duplicated existing ehentai.default_multi)"
            ));
        } else {
            if implied.is_empty() {
                bail!(
                    "Legacy ehentai.send_archive = false with ehentai.upload_telegraph = false \
                     produces an empty ehentai.default_multi; please configure ehentai.default_multi \
                     explicitly (for example [\"zip\"] or [\"telegraph\"])"
                );
            }
            let mut arr = Array::new();
            for mode in &implied {
                arr.push(mode.as_str());
            }
            let target = ensure_toml_table(doc, "ehentai")?;
            target.insert("default_multi", toml_edit::value(arr));
            report.migrated.push((
                legacy_source_label.to_string(),
                format!("ehentai.default_multi = {}", format_multi_list(&implied)),
            ));
        }

        if should_enable_telegraph_auto_create(
            legacy_upload_telegraph,
            has_telegraph_access_token,
            has_explicit_auto_create_account,
            has_legacy_eh_telegraph_token,
        ) {
            let target = ensure_toml_table(doc, "telegraph")?;
            target.insert("auto_create_account", toml_edit::value(true));
            report.added.push(
                "telegraph.auto_create_account = true (compatibility for legacy ehentai.upload_telegraph = true without [telegraph])"
                    .to_string(),
            );
            report.warnings.push(
                "Enabled 'telegraph.auto_create_account = true' to preserve legacy ehentai.upload_telegraph = true behavior without [telegraph]; consider setting a persistent [telegraph].access_token."
                    .to_string(),
            );
        }
    }

    // Remove section tables that became empty solely because their legacy keys were migrated/removed.
    for (section, removed_any) in [
        ("content", removed_from_content),
        ("scheduler", removed_from_scheduler),
    ] {
        if removed_any
            && doc
                .get(section)
                .and_then(Item::as_table_like)
                .is_some_and(|table| table.is_empty())
        {
            doc.remove(section);
        }
    }

    Ok(report)
}
