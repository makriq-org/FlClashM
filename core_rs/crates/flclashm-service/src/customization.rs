//! Provider header customization (`flclashm-view`, `flclashm-settings`, `flclashm-widgets`,
//! `flclashm-special`, legacy `flclashx-*` headers) and applied-settings retention.
//!
//! Direct port of Go `core/backend/service/{customization,customization_view,applied_settings}.go`.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::profiles::ProfileRepository;
use crate::store::{CatalogDocument, StorageError};
use crate::subscriptions::{extract_string_map, provider_header, provider_special};

const PROVIDER_WIDGETS_SETTING: &str = "app.dashboardWidgets";
const FORCED_WIDGETS_BACKUP: &str = "app.dashboardWidgets.forced";

const DEFAULT_PRIMARY_COLORS: [u64; 7] = [
    0xFF795548, 0xFF03A9F4, 0xFFFFFF00, 0xFFBBC9CC, 0xFFABD397, 0xFFD8C0C3, 0xFF665390,
];

const KNOWN_WIDGETS: [&str; 22] = [
    "networkSpeed",
    "outboundModeV2",
    "outboundMode",
    "trafficUsage",
    "announce",
    "metainfo",
    "networkDetection",
    "tunButton",
    "vpnButton",
    "systemProxyButton",
    "intranetIp",
    "memoryInfo",
    "changeServerButton",
    "serviceInfo",
    "zashboardButton",
    "currentOutbound",
    "announcement",
    "networkTakeover",
    "serviceStatus",
    "profiles",
    "proxyGroups",
    "connectionStats",
];

const APP_SWITCH_FIELDS: [(&str, &str); 7] = [
    ("minimize", "minimizeOnExit"),
    ("autorun", "autoLaunch"),
    ("shadowstart", "silentLaunch"),
    ("autostart", "autoRun"),
    ("autoupdate", "autoCheckUpdate"),
    ("openlogs", "openLogs"),
    ("closeconnections", "closeConnections"),
];

#[derive(Clone, Debug)]
struct ViewField {
    setting: &'static str,
    field: &'static str,
    fallback: Option<Value>,
}

fn view_key_fields(key: &str) -> Vec<ViewField> {
    match key {
        "view.proxies.type" => vec![ViewField {
            setting: "proxiesStyle",
            field: "type",
            fallback: Some(json!("list")),
        }],
        "view.proxies.sort" => vec![ViewField {
            setting: "proxiesStyle",
            field: "sortType",
            fallback: Some(json!("none")),
        }],
        "view.proxies.layout" => vec![ViewField {
            setting: "proxiesStyle",
            field: "layout",
            fallback: Some(json!("standard")),
        }],
        "view.proxies.icon" => vec![ViewField {
            setting: "proxiesStyle",
            field: "iconStyle",
            fallback: Some(json!("filled")),
        }],
        "view.proxies.card" => vec![ViewField {
            setting: "proxiesStyle",
            field: "cardType",
            fallback: Some(json!("standard")),
        }],
        "view.proxies.hidetimeout" => vec![ViewField {
            setting: "proxiesStyle",
            field: "hideTimeoutProxies",
            fallback: Some(json!(false)),
        }],
        "view.app.theme" => vec![ViewField {
            setting: "themeProps",
            field: "themeMode",
            fallback: Some(json!("system")),
        }],
        "view.app.navbar" => vec![ViewField {
            setting: "appSetting",
            field: "floatingNavigationBar",
            fallback: Some(json!(true)),
        }],
        "view.app.tabs" => vec![ViewField {
            setting: "appSetting",
            field: "tabAnimation",
            fallback: Some(json!("fade")),
        }],
        "view.app.glass" => vec![ViewField {
            setting: "themeProps",
            field: "liquidGlass",
            fallback: Some(json!("none")),
        }],
        "view.app.black" => vec![ViewField {
            setting: "themeProps",
            field: "pureBlack",
            fallback: Some(json!(false)),
        }],
        "view.app.color" => vec![
            ViewField {
                setting: "themeProps",
                field: "primaryColor",
                fallback: None,
            },
            ViewField {
                setting: "themeProps",
                field: "primaryColors",
                fallback: None,
            },
            ViewField {
                setting: "themeProps",
                field: "colorStyle",
                fallback: Some(json!("vivid")),
            },
            ViewField {
                setting: "themeProps",
                field: "schemeVariant",
                fallback: None,
            },
        ],
        "app.minimizeOnExit" => vec![ViewField {
            setting: "appSetting",
            field: "minimizeOnExit",
            fallback: Some(json!(false)),
        }],
        "app.autoLaunch" => vec![ViewField {
            setting: "appSetting",
            field: "autoLaunch",
            fallback: Some(json!(false)),
        }],
        "app.silentLaunch" => vec![ViewField {
            setting: "appSetting",
            field: "silentLaunch",
            fallback: Some(json!(false)),
        }],
        "app.autoRun" => vec![ViewField {
            setting: "appSetting",
            field: "autoRun",
            fallback: Some(json!(false)),
        }],
        "app.autoCheckUpdate" => vec![ViewField {
            setting: "appSetting",
            field: "autoCheckUpdate",
            fallback: Some(json!(false)),
        }],
        "app.openLogs" => vec![ViewField {
            setting: "appSetting",
            field: "openLogs",
            fallback: Some(json!(false)),
        }],
        "app.closeConnections" => vec![ViewField {
            setting: "appSetting",
            field: "closeConnections",
            fallback: Some(json!(true)),
        }],
        "app.hideIp" => vec![ViewField {
            setting: "appSetting",
            field: "hideIp",
            fallback: Some(json!(false)),
        }],
        "app.vibration" => vec![ViewField {
            setting: "appSetting",
            field: "vibration",
            fallback: Some(json!(true)),
        }],
        "app.dashboardWidgets" => vec![ViewField {
            setting: "appSetting",
            field: "dashboardWidgets",
            fallback: None,
        }],
        _ => Vec::new(),
    }
}

fn view_choices(key: &str) -> &'static [&'static str] {
    match key {
        "view.proxies.type" => &["list", "tab"],
        "view.proxies.sort" => &["none", "delay", "name"],
        "view.proxies.layout" => &["loose", "standard", "tight"],
        "view.proxies.icon" => &["filled", "plain", "hidden"],
        "view.proxies.card" => &["loose", "standard", "compact", "oneline"],
        "view.proxies.hidetimeout" => &["true", "false"],
        "view.app.theme" => &["auto", "system", "light", "dark"],
        "view.app.navbar" => &["floating", "docked"],
        "view.app.tabs" => &["slide", "fade"],
        "view.app.glass" => &["none", "standard", "ultra"],
        "view.app.black" => &["true", "false"],
        "app.style" => &["vivid", "tinted", "soft", "monochrome"],
        _ => &[],
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeaderBackup {
    present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
}

/// Decodes a provider header (percent-unescape + base64 std/raw/url fallback to literal UTF-8).
pub fn decode_provider_header(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let normalized = percent_unescape(trimmed);
    for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
        if let Ok(decoded) = engine.decode(normalized.as_bytes())
            && let Ok(text) = std::str::from_utf8(&decoded)
        {
            return text.trim().to_owned();
        }
    }
    trimmed.to_owned()
}

fn percent_unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(h) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(h, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Applies provider customization headers for the currently selected profile.
pub fn customize_settings(
    repo: &ProfileRepository,
    metadata: &Map<String, Value>,
    is_new: bool,
    selecting: bool,
) -> Result<(), StorageError> {
    for _ in 0..8 {
        match customize_settings_once(repo, metadata, is_new, selecting) {
            Ok(()) => return Ok(()),
            Err(StorageError::Conflict { .. }) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(StorageError::Conflict {
        expected: repo.revision(),
        actual: repo.revision(),
    })
}

fn customize_settings_once(
    repo: &ProfileRepository,
    metadata: &Map<String, Value>,
    is_new: bool,
    selecting: bool,
) -> Result<(), StorageError> {
    let headers = extract_string_map(metadata.get("providerHeaders"));
    let catalog = repo.snapshot();
    let app = catalog
        .settings
        .get("appSetting")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let override_provider = app
        .get("overrideProviderSettings")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut writer = SettingsWriter::new(&catalog, app);
    let header_val = |suffix: &str| {
        provider_header(&headers, suffix)
            .map(str::trim)
            .unwrap_or("")
            .to_owned()
    };

    let has_settings = (headers.contains_key("flclashm-settings")
        || headers.contains_key("flclashx-settings"))
        && !header_val("settings").is_empty();
    let has_custom =
        headers.contains_key("flclashm-custom") || headers.contains_key("flclashx-custom");
    let trigger = header_val("custom").to_ascii_lowercase();
    let controls_only = trigger == "add" && !is_new && selecting;
    let legacy = trigger == "update" || (trigger == "add" && is_new) || controls_only;

    if has_settings && !override_provider && (legacy || !has_custom) {
        let enabled: BTreeSet<String> = header_val("settings")
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        for (flag, field) in APP_SWITCH_FIELDS {
            let control = flag == "openlogs" || flag == "closeconnections";
            if controls_only && !control {
                continue;
            }
            writer.set(
                &format!("app.{field}"),
                field,
                Value::Bool(enabled.contains(flag)),
            );
        }
    }

    if !controls_only {
        let denied = provider_special(&headers, "denywidgets");
        if !denied {
            writer.release_forced_widgets();
        }
        let widgets = provider_widgets(&header_val("widgets"));
        if !widgets.is_empty() && (legacy || !has_custom) {
            writer.set_widgets(&widgets, denied);
        }
        if legacy {
            writer.apply_legacy_hex(&header_val("hex"));
        }
    }

    writer.apply_view(&headers);
    writer.apply_specials(&headers);
    writer.commit(repo)
}

fn provider_widgets(raw: &str) -> Vec<String> {
    let mut names = BTreeMap::new();
    for name in KNOWN_WIDGETS {
        names.insert(name.to_ascii_lowercase(), name);
    }
    let mut widgets = Vec::new();
    let mut seen = BTreeSet::new();
    for part in raw.split(',') {
        let key = part.trim().to_ascii_lowercase();
        if let Some(&canonical) = names.get(&key)
            && seen.insert(canonical)
        {
            widgets.push(canonical.to_owned());
        }
    }
    widgets
}

struct SettingsWriter {
    revision: u64,
    settings: BTreeMap<String, Map<String, Value>>,
    owned: BTreeSet<String>,
    panel_set: Vec<String>,
    backup: BTreeMap<String, HeaderBackup>,
    writes: BTreeMap<String, BTreeMap<String, Value>>,
    keys: Vec<String>,
    touched: BTreeSet<String>,
    special_keys: BTreeSet<String>,
    forced_keys: BTreeSet<String>,
}

impl SettingsWriter {
    fn new(catalog: &CatalogDocument, app: Map<String, Value>) -> Self {
        let mut settings = BTreeMap::new();
        for name in ["proxiesStyle", "themeProps"] {
            let obj = catalog
                .settings
                .get(name)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            settings.insert(name.to_owned(), obj);
        }

        let mut owned = BTreeSet::new();
        if let Some(arr) = app.get("ownedSettings").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    owned.insert(s.to_owned());
                }
            }
        }
        let panel_set: Vec<String> = app
            .get("panelSetSettings")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let backup: BTreeMap<String, HeaderBackup> = app
            .get("headerBackup")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        settings.insert("appSetting".to_owned(), app);

        Self {
            revision: catalog.revision,
            settings,
            owned,
            panel_set,
            backup,
            writes: BTreeMap::new(),
            keys: Vec::new(),
            touched: BTreeSet::new(),
            special_keys: BTreeSet::new(),
            forced_keys: BTreeSet::new(),
        }
    }

    fn set(&mut self, key: &str, field: &str, value: Value) {
        if !self.writes.contains_key(key) {
            self.keys.push(key.to_owned());
        }
        self.writes
            .entry(key.to_owned())
            .or_default()
            .insert(field.to_owned(), value);
    }

    fn set_palette_color(&mut self, color: u64) {
        let mut colors: Vec<u64> = match self
            .settings
            .get("themeProps")
            .and_then(|m| m.get("primaryColors"))
        {
            None => DEFAULT_PRIMARY_COLORS.to_vec(),
            Some(val) => serde_json::from_value(val.clone()).unwrap_or_default(),
        };
        if !colors.contains(&color) {
            colors.push(color);
        }
        self.set("view.app.color", "primaryColors", json!(colors));
    }

    fn set_widgets(&mut self, widgets: &[String], denied: bool) {
        if widgets.is_empty() {
            return;
        }
        if denied {
            if !self.backup.contains_key("appSetting.dashboardWidgets") {
                self.remember("appSetting", "dashboardWidgets");
            }
            self.backup.insert(
                FORCED_WIDGETS_BACKUP.to_owned(),
                HeaderBackup {
                    present: true,
                    value: Some(Value::Bool(true)),
                },
            );
            if let Some(app) = self.settings.get_mut("appSetting") {
                app.insert("dashboardWidgets".to_owned(), json!(widgets));
            }
            self.touched.insert("appSetting".to_owned());
            self.set(PROVIDER_WIDGETS_SETTING, "dashboardWidgets", json!(widgets));
            self.forced_keys.insert(PROVIDER_WIDGETS_SETTING.to_owned());
            if !self.panel_set.iter().any(|k| k == PROVIDER_WIDGETS_SETTING) {
                self.panel_set.push(PROVIDER_WIDGETS_SETTING.to_owned());
            }
            return;
        }
        if self.owned.contains(PROVIDER_WIDGETS_SETTING) {
            self.forget(PROVIDER_WIDGETS_SETTING);
            return;
        }
        self.set(PROVIDER_WIDGETS_SETTING, "dashboardWidgets", json!(widgets));
    }

    fn release_forced_widgets(&mut self) {
        let is_forced = self
            .backup
            .get(FORCED_WIDGETS_BACKUP)
            .is_some_and(|b| b.present);
        if !is_forced {
            return;
        }
        self.backup.remove(FORCED_WIDGETS_BACKUP);
        self.restore("appSetting", "dashboardWidgets");
        self.panel_set.retain(|k| k != PROVIDER_WIDGETS_SETTING);
    }

    fn apply_legacy_hex(&mut self, raw: &str) {
        let parts: Vec<&str> = raw.split(':').collect();
        let mut hex_val = parts[0].trim().replace('#', "");
        if hex_val.len() != 6 && hex_val.len() != 8 {
            return;
        }
        if hex_val.len() == 6 {
            hex_val = format!("FF{hex_val}");
        }
        let Ok(color) = u32::from_str_radix(&hex_val, 16) else {
            return;
        };
        let color = u64::from(color);
        self.set("view.app.color", "primaryColor", json!(color));
        self.set_palette_color(color);
        let pure_black = parts[1..]
            .iter()
            .any(|p| p.trim().eq_ignore_ascii_case("pureblack"));
        self.set("view.app.black", "pureBlack", Value::Bool(pure_black));
        if parts.len() > 1 {
            let variant = parts[1].trim();
            for known in [
                "tonalSpot",
                "fidelity",
                "monochrome",
                "neutral",
                "vibrant",
                "expressive",
                "content",
                "rainbow",
                "fruitSalad",
            ] {
                if variant.eq_ignore_ascii_case(known) {
                    self.set("view.app.color", "schemeVariant", json!(known));
                    break;
                }
            }
        }
    }

    fn apply_view(&mut self, headers: &BTreeMap<String, String>) {
        let raw = provider_header(headers, "view").unwrap_or("");
        for entry in raw.split(';') {
            let Some((raw_k, raw_v)) = entry.split_once(':') else {
                continue;
            };
            let mut key = raw_k.trim().to_ascii_lowercase();
            let mut value = raw_v.trim().to_ascii_lowercase();
            if !key.contains('.') {
                key = format!("proxies.{key}");
            }
            if key == "app.board" {
                continue;
            }
            match key.as_str() {
                "app.color" => {
                    if let Some(color) = view_color(&value) {
                        self.set("view.app.color", "primaryColor", json!(color));
                        self.set_palette_color(color);
                    }
                    continue;
                }
                "app.style" => {
                    if view_choices("app.style").contains(&value.as_str()) {
                        self.set("view.app.color", "colorStyle", json!(value));
                    }
                    continue;
                }
                _ => {}
            }
            if key == "proxies.icon" {
                value = match value.as_str() {
                    "icon" | "standard" => "filled".to_owned(),
                    "none" => "hidden".to_owned(),
                    _ => value,
                };
            }
            if key == "proxies.card" {
                value = match value.as_str() {
                    "expand" => "loose".to_owned(),
                    "shrink" => "standard".to_owned(),
                    "min" => "oneline".to_owned(),
                    _ => value,
                };
            }
            let canonical = canonical_view_key(&key);
            let fields = view_key_fields(&canonical);
            if fields.is_empty() || !view_choices(&canonical).contains(&value.as_str()) {
                continue;
            }
            let field_name = fields[0].field;
            match canonical.as_str() {
                "view.app.navbar" => {
                    self.set(&canonical, field_name, Value::Bool(value == "floating"));
                }
                "view.app.black" | "view.proxies.hidetimeout" => {
                    self.set(
                        &canonical,
                        field_name,
                        Value::Bool(matches!(value.as_str(), "true" | "yes" | "1")),
                    );
                }
                "view.app.theme" => {
                    let mode = match value.as_str() {
                        "auto" | "system" => Some("system"),
                        "light" => Some("light"),
                        "dark" => Some("dark"),
                        _ => None,
                    };
                    if let Some(m) = mode {
                        self.set(&canonical, field_name, json!(m));
                    }
                }
                _ => {
                    self.set(&canonical, field_name, json!(value));
                }
            }
        }
    }

    fn apply_specials(&mut self, headers: &BTreeMap<String, String>) {
        self.special("app.hideIp", provider_special(headers, "hideip"), true);
        self.special(
            "app.vibration",
            provider_special(headers, "novibrate"),
            false,
        );
    }

    fn special(&mut self, key: &str, said: bool, on: bool) {
        self.special_keys.insert(key.to_owned());
        let field = key.strip_prefix("app.").unwrap_or(key);
        let name = format!("appSetting.{field}");
        if let Some(entry) = self.backup.get(&name)
            && (!entry.present || !entry.value.as_ref().is_some_and(Value::is_boolean))
        {
            self.backup.remove(&name);
            self.touched.insert("appSetting".to_owned());
        }
        if self.owned.contains(key) {
            self.forget(key);
            return;
        }
        if said {
            if !self.backup.contains_key(&name) {
                if self.panel_set.iter().any(|k| k == key) {
                    self.backup.insert(
                        name,
                        HeaderBackup {
                            present: true,
                            value: Some(Value::Bool(!on)),
                        },
                    );
                } else {
                    self.remember("appSetting", field);
                }
            }
            if let Some(app) = self.settings.get_mut("appSetting") {
                app.insert(field.to_owned(), Value::Bool(on));
            }
            self.touched.insert("appSetting".to_owned());
            self.set(key, field, Value::Bool(on));
            if !self.panel_set.iter().any(|k| k == key) {
                self.panel_set.push(key.to_owned());
            }
            return;
        }
        if !self.panel_set.iter().any(|k| k == key) && !self.backup.contains_key(&name) {
            return;
        }
        if let Some(entry) = self.backup.remove(&name) {
            if let Some(app) = self.settings.get_mut("appSetting") {
                if entry.present {
                    if let Some(val) = entry.value {
                        app.insert(field.to_owned(), val);
                    }
                } else {
                    app.remove(field);
                }
            }
        } else if let Some(app) = self.settings.get_mut("appSetting") {
            app.insert(field.to_owned(), Value::Bool(!on));
        }
        self.panel_set.retain(|k| k != key);
        self.touched.insert("appSetting".to_owned());
    }

    fn remember(&mut self, setting: &str, field: &str) {
        let existing = self
            .settings
            .get(setting)
            .and_then(|m| m.get(field))
            .cloned();
        let key = format!("{setting}.{field}");
        match existing {
            Some(val) => {
                self.backup.insert(
                    key,
                    HeaderBackup {
                        present: true,
                        value: Some(val),
                    },
                );
            }
            None => {
                self.backup.insert(
                    key,
                    HeaderBackup {
                        present: false,
                        value: None,
                    },
                );
            }
        }
        self.touched.insert("appSetting".to_owned());
    }

    fn restore(&mut self, setting: &str, field: &str) {
        let key = format!("{setting}.{field}");
        let Some(entry) = self.backup.remove(&key) else {
            return;
        };
        if let Some(obj) = self.settings.get_mut(setting) {
            if entry.present {
                if let Some(val) = entry.value {
                    obj.insert(field.to_owned(), val);
                }
            } else {
                obj.remove(field);
            }
        }
        self.touched.insert(setting.to_owned());
    }

    fn forget(&mut self, key: &str) {
        for f in view_key_fields(key) {
            let bk = format!("{}.{}", f.setting, f.field);
            if self.backup.remove(&bk).is_some() {
                self.touched.insert("appSetting".to_owned());
            }
        }
        self.backup.remove(&format!("{key}.on"));
    }

    fn commit(mut self, repo: &ProfileRepository) -> Result<(), StorageError> {
        self.keys.sort();
        let keys = self.keys.clone();
        for key in keys {
            let fields = view_key_fields(&key);
            if fields.is_empty()
                || self.special_keys.contains(&key)
                || self.forced_keys.contains(&key)
            {
                continue;
            }
            if self.owned.contains(&key) {
                self.forget(&key);
                continue;
            }
            for f in fields {
                let held_val = self.writes.get(&key).and_then(|m| m.get(f.field)).cloned();
                let Some(val) = held_val else {
                    continue;
                };
                let bk = format!("{}.{}", f.setting, f.field);
                if !self.backup.contains_key(&bk) {
                    self.remember(f.setting, f.field);
                }
                if let Some(obj) = self.settings.get_mut(f.setting) {
                    obj.insert(f.field.to_owned(), val);
                }
                self.touched.insert(f.setting.to_owned());
            }
            if !self.panel_set.iter().any(|k| k == &key) {
                self.panel_set.push(key);
            }
        }

        let current_panel_set = std::mem::take(&mut self.panel_set);
        let mut kept = Vec::with_capacity(current_panel_set.len());
        for key in current_panel_set {
            if self.writes.contains_key(&key) || self.owned.contains(&key) {
                kept.push(key);
                continue;
            }
            let mut restored = false;
            let fields = view_key_fields(&key);
            for f in &fields {
                let bk = format!("{}.{}", f.setting, f.field);
                if self.backup.contains_key(&bk) {
                    self.restore(f.setting, f.field);
                    restored = true;
                }
            }
            if !restored {
                for f in fields {
                    if let Some(fallback) = f.fallback {
                        if let Some(obj) = self.settings.get_mut(f.setting) {
                            obj.insert(f.field.to_owned(), fallback);
                        }
                        self.touched.insert(f.setting.to_owned());
                    }
                }
            }
        }
        self.panel_set = kept;

        let mut patch = Map::new();
        if !self.panel_set.is_empty() || self.touched.contains("appSetting") {
            if let Some(app) = self.settings.get_mut("appSetting") {
                app.insert("panelSetSettings".to_owned(), json!(self.panel_set));
                if !self.backup.is_empty() {
                    app.insert(
                        "headerBackup".to_owned(),
                        serde_json::to_value(&self.backup).unwrap_or_else(|_| json!({})),
                    );
                } else {
                    app.remove("headerBackup");
                }
            }
            self.touched.insert("appSetting".to_owned());
        }
        for (name, obj) in self.settings {
            if !self.touched.contains(&name) {
                continue;
            }
            patch.insert(name, Value::Object(obj));
        }
        if patch.is_empty() {
            return Ok(());
        }
        repo.replace_header_settings(&patch, self.revision)
    }
}

fn canonical_view_key(key: &str) -> String {
    let trimmed = key.trim().to_ascii_lowercase();
    if trimmed.starts_with("view.app.") || trimmed.starts_with("view.proxies.") {
        return trimmed;
    }
    if trimmed.starts_with("app.") || trimmed.starts_with("proxies.") {
        return format!("view.{trimmed}");
    }
    trimmed
}

fn view_color(value: &str) -> Option<u64> {
    let hex = value
        .strip_prefix('#')
        .unwrap_or(value)
        .to_ascii_uppercase();
    if hex.len() != 6 && hex.len() != 8 {
        return None;
    }
    u64::from_str_radix(&hex, 16).ok()?;
    let full = if hex.len() == 6 {
        format!("FF{hex}")
    } else {
        hex
    };
    u32::from_str_radix(&full, 16).ok().map(u64::from)
}

/// Retains resolved network hints from an applied runtime plan back into `patchClashConfig`,
/// respecting `noglobal` restrictions and Android `mixed-port` ownership.
pub fn retain_applied_settings(
    repo: &ProfileRepository,
    platform: &str,
    applied_plan_payload: &Value,
    applied_input: &Value,
) {
    let catalog = repo.snapshot();
    let captured_rev = applied_input
        .get("catalogRevision")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if captured_rev != catalog.revision {
        return;
    }
    let Some(applied_patch) = applied_plan_payload.get("patch").and_then(Value::as_object) else {
        return;
    };
    let current = catalog
        .settings
        .get("patchClashConfig")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let owns_mixed_port = applied_input
        .get("settings")
        .and_then(|s| s.get("appSetting"))
        .and_then(|a| a.get("ownedSettings"))
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("clash.mixed-port")));

    let headers = extract_string_map(
        applied_input
            .get("profile")
            .and_then(|p| p.get("metadata"))
            .and_then(|m| m.get("providerHeaders")),
    );

    let mut patch = Map::new();
    for key in [
        "ipv6",
        "allow-lan",
        "mixed-port",
        "find-process-mode",
        "mode",
    ] {
        if key == "mode" && provider_special(&headers, "noglobal") {
            continue;
        }
        let Some(val) = applied_patch.get(key) else {
            continue;
        };
        if key == "mixed-port"
            && platform == "android"
            && !owns_mixed_port
            && val.as_i64() == Some(0)
        {
            continue;
        }
        if current.get(key) != Some(val) {
            patch.insert(key.to_owned(), val.clone());
        }
    }

    let current_stack = current.get("tun").and_then(|t| t.get("stack"));
    let resolved_stack = applied_patch.get("tun").and_then(|t| t.get("stack"));
    if let Some(stack) = resolved_stack
        && current_stack != Some(stack)
    {
        patch.insert("tun".to_owned(), json!({ "stack": stack }));
    }

    if patch.is_empty() {
        return;
    }
    let mut settings_patch = Map::new();
    settings_patch.insert("patchClashConfig".to_owned(), Value::Object(patch));
    let _ = repo.update_settings(&settings_patch, catalog.revision);
}
