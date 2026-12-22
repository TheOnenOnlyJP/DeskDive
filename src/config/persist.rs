//! Atomic non-destructive config persistence for runtime settings.
use super::{
    AppConfig, ModelEdit, ProviderConfig, RecordingSettings, RoleRoute, credentials, looks_secret,
};
use crate::daemon::{RuntimeSettings, RuntimeSettingsPatch};
use std::{fs, io, path::Path};
use toml_edit::{DocumentMut, InlineTable, Item, Table, TableLike, Value};

pub use super::ModelEdit as ConfigModelEdit;

fn field(
    doc: &mut DocumentMut,
    section: &str,
    key: &str,
    value: impl serde::Serialize,
) -> io::Result<()> {
    let table = doc
        .entry(section)
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or(io::ErrorKind::InvalidData)?;
    let mut new = match serde_json::to_value(value)? {
        serde_json::Value::String(s) => Value::from(s),
        serde_json::Value::Bool(b) => Value::from(b),
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) {
        *new.decor_mut() = old.decor().clone();
        *old = new;
    } else {
        table.insert(key, Item::Value(new));
    }
    Ok(())
}

/// Lock the read/modify/rename sequence using the same lock as config migration.
pub fn save_runtime_settings(path: &Path, s: &RuntimeSettings) -> io::Result<()> {
    let patch = RuntimeSettingsPatch {
        mode: Some(s.mode),
        pacing: Some(s.pacing),
        motion_trail: Some(s.motion_trail),
        skin: Some(s.skin.clone()),
        locale: Some(s.locale),
        hud_anchor: Some(s.hud_anchor),
        hud_style: Some(s.hud_style),
        muted: None,
    };
    save_runtime_settings_patch(path, &patch)
}

/// Persist only the fields explicitly changed in `patch` after normalizing legacy configs.
pub fn save_runtime_settings_patch(path: &Path, p: &RuntimeSettingsPatch) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let _guard = credentials::lock(path)?;
    let source = match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => "version = 1\n[routing]\n".into(),
        other => other?,
    };
    let mut doc = source
        .parse::<DocumentMut>()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    if super::is_v1(&doc) {
        AppConfig::from_toml_str(&source).map_err(|_| io::ErrorKind::InvalidData)?;
    } else {
        doc = super::migrate::migrate_document(&source, doc)
            .map_err(|_| io::ErrorKind::InvalidData)?;
    }
    if let Some(mode) = p.mode {
        field(&mut doc, "control", "execution_mode", mode)?;
    }
    if let Some(pacing) = p.pacing {
        field(&mut doc, "control", "pacing", pacing)?;
    }
    if let Some(locale) = p.locale {
        field(&mut doc, "ui", "locale", locale)?;
    }
    if let Some(skin) = &p.skin {
        field(&mut doc, "ui", "skin", skin)?;
    }
    if let Some(trail) = p.motion_trail {
        field(&mut doc, "ui", "motion_trail", trail)?;
    }
    if let Some(anchor) = p.hud_anchor {
        field(&mut doc, "ui", "hud_anchor", anchor)?;
    }
    if let Some(style) = p.hud_style {
        field(&mut doc, "ui", "hud_style", style)?;
    }
    let output = doc.to_string();
    AppConfig::from_toml_str(&output).map_err(|_| io::ErrorKind::InvalidData)?;
    credentials::replace(path, output.as_bytes())
}

fn valid_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && !matches!(
            name,
            "disabled" | "passthrough" | "local" | "direct" | "uia" | "os"
        )
        && !looks_secret(name)
}

fn set_route(routing: &mut dyn TableLike, role: &str, route: &RoleRoute) -> io::Result<()> {
    let mut next = match route {
        RoleRoute::Named(name) => Value::from(name.as_str()),
        RoleRoute::WithModel { provider, model } => {
            if !valid_provider_name(provider) || model.trim().is_empty() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            if let Some(table) = routing.get_mut(role).and_then(Item::as_table_like_mut) {
                for (key, text) in [("provider", provider), ("model", model)] {
                    if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut)
                        && old.as_str() != Some(text)
                    {
                        let mut new = Value::from(text.as_str());
                        *new.decor_mut() = old.decor().clone();
                        *old = new;
                    }
                }
                return Ok(());
            }
            let mut inline = InlineTable::new();
            inline.insert("provider", Value::from(provider.as_str()));
            inline.insert("model", Value::from(model.as_str()));
            Value::InlineTable(inline)
        }
    };
    if let Some(old) = routing.get(role).and_then(Item::as_value) {
        *next.decor_mut() = old.decor().clone();
    }
    routing.insert(role, Item::Value(next));
    Ok(())
}

fn sync_provider_table(target: &mut dyn TableLike, provider: &ProviderConfig) -> io::Result<()> {
    provider
        .validate()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let serialized = toml::to_string(provider).map_err(|_| io::ErrorKind::InvalidData)?;
    let parsed = serialized
        .parse::<DocumentMut>()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    sync_provider_fields(target, parsed.into_table());
    Ok(())
}

fn sync_provider_fields(target: &mut dyn TableLike, mut fields: Table) {
    let mut stale = Vec::new();
    for (key, old) in target.iter_mut() {
        // Provider and cache keys are lowercase. PublicHttpHeaders normalizes names
        // on input, so keep the operator's spelling and comments on matching keys.
        let Some(next) = fields.remove(&key.get().to_ascii_lowercase()) else {
            stale.push(key.get().to_owned());
            continue;
        };
        match (old.as_table_like_mut(), next) {
            (Some(table), Item::Table(nested)) => sync_provider_fields(table, nested),
            (_, mut next) => {
                if let (Some(before), Some(after)) = (old.as_value(), next.as_value_mut()) {
                    if (before.is_str() && before.as_str() == after.as_str())
                        || (before.is_integer() && before.as_integer() == after.as_integer())
                    {
                        continue;
                    }
                    *after.decor_mut() = before.decor().clone();
                }
                *old = next;
            }
        }
    }
    for key in stale {
        target.remove(&key);
    }
    for (key, item) in fields {
        target.insert(&key, item);
    }
}

/// Apply one validated provider or role-binding edit atomically without rewriting
/// untouched config sections, comments, or credentials.
pub fn save_model_edit(path: &Path, edit: ModelEdit) -> io::Result<AppConfig> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let _guard = credentials::lock(path)?;
    let source = match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => "version = 1\n[routing]\n".into(),
        other => other?,
    };
    let mut doc = source
        .parse::<DocumentMut>()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    if !super::is_v1(&doc) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Run `deskdive config migrate --preview` before editing legacy configuration",
        ));
    }
    let current = AppConfig::from_toml_str(&source)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

    match edit {
        ModelEdit::Add { name, provider } => {
            if !valid_provider_name(&name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid provider name",
                ));
            }
            if current.providers.contains_key(&name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Provider already exists",
                ));
            }
            let providers = doc
                .entry("providers")
                .or_insert(Item::Table(Table::new()))
                .as_table_like_mut()
                .ok_or(io::ErrorKind::InvalidData)?;
            let mut table = Table::new();
            sync_provider_table(&mut table, &provider)?;
            providers.insert(&name, Item::Table(table));
        }
        ModelEdit::Edit {
            original,
            name,
            provider,
        } => {
            if !current.providers.contains_key(&original) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Provider does not exist",
                ));
            }
            if !valid_provider_name(&name)
                || (original != name && current.providers.contains_key(&name))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid or duplicate provider name",
                ));
            }
            let providers = doc
                .entry("providers")
                .or_insert(Item::Table(Table::new()))
                .as_table_like_mut()
                .ok_or(io::ErrorKind::InvalidData)?;
            if original == name
                && let Some(existing) = providers.get_mut(&name).and_then(Item::as_table_like_mut)
            {
                sync_provider_table(existing, &provider)?;
            } else {
                let mut table = providers
                    .remove(&original)
                    .and_then(|item| item.into_table().ok())
                    .unwrap_or_default();
                sync_provider_table(&mut table, &provider)?;
                providers.insert(&name, Item::Table(table));
            }
            if original != name {
                let mut renamed = Vec::new();
                for (role, route) in current.routing.iter() {
                    if route.provider() == original {
                        let next = match route {
                            RoleRoute::Named(_) => RoleRoute::Named(name.clone()),
                            RoleRoute::WithModel { model, .. } => RoleRoute::WithModel {
                                provider: name.clone(),
                                model: model.clone(),
                            },
                        };
                        renamed.push((role, next));
                    }
                }
                if !renamed.is_empty() {
                    let routing = doc
                        .entry("routing")
                        .or_insert(Item::Table(Table::new()))
                        .as_table_like_mut()
                        .ok_or(io::ErrorKind::InvalidData)?;
                    for (role, route) in renamed {
                        set_route(routing, role, &route)?;
                    }
                }
            }
        }
        ModelEdit::Remove { name } => {
            if !current.providers.contains_key(&name) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Provider does not exist",
                ));
            }
            if current
                .routing
                .iter()
                .any(|(_, route)| route.provider() == name)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Provider is still bound to a role",
                ));
            }
            if let Some(providers) = doc.get_mut("providers").and_then(Item::as_table_like_mut) {
                providers.remove(&name);
            }
        }
        ModelEdit::Bind { role, route } => {
            if !matches!(
                role.as_str(),
                "speech" | "brain" | "decide" | "motor" | "verify"
            ) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "Unknown role"));
            }
            let routing = doc
                .entry("routing")
                .or_insert(Item::Table(Table::new()))
                .as_table_like_mut()
                .ok_or(io::ErrorKind::InvalidData)?;
            set_route(routing, &role, &route)?;
        }
    }

    let output = doc.to_string();
    let updated = AppConfig::from_toml_str(&output)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    credentials::replace(path, output.as_bytes())?;
    Ok(updated)
}

/// Persist operator recording settings without rewriting untouched sections or comments.
pub fn save_recording_settings(path: &Path, settings: &RecordingSettings) -> io::Result<AppConfig> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let _guard = credentials::lock(path)?;
    let source = match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => "version = 1\n[routing]\n".into(),
        other => other?,
    };
    let mut doc = source
        .parse::<DocumentMut>()
        .map_err(|_| io::ErrorKind::InvalidData)?;
    if !super::is_v1(&doc) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Run `deskdive config migrate --preview` before editing legacy configuration",
        ));
    }
    AppConfig::from_toml_str(&source)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let table = doc
        .entry("recording")
        .or_insert(Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or(io::ErrorKind::InvalidData)?;
    match settings.output_dir.as_deref() {
        Some(dir) => {
            let mut value = Value::from(dir);
            if let Some(old) = table.get("output_dir").and_then(Item::as_value) {
                *value.decor_mut() = old.decor().clone();
            }
            table.insert("output_dir", Item::Value(value));
        }
        None => {
            table.remove("output_dir");
        }
    }
    {
        let mut value = Value::from(settings.include_hud);
        if let Some(old) = table.get("include_hud").and_then(Item::as_value) {
            *value.decor_mut() = old.decor().clone();
        }
        table.insert("include_hud", Item::Value(value));
    }
    match settings.max_disk_mb {
        Some(limit) => {
            let mut value =
                Value::from(i64::try_from(limit).map_err(|_| io::ErrorKind::InvalidInput)?);
            if let Some(old) = table.get("max_disk_mb").and_then(Item::as_value) {
                *value.decor_mut() = old.decor().clone();
            }
            table.insert("max_disk_mb", Item::Value(value));
        }
        None => {
            table.remove("max_disk_mb");
        }
    }
    let output = doc.to_string();
    let updated = AppConfig::from_toml_str(&output)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    credentials::replace(path, output.as_bytes())?;
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_edits_preserve_comments_update_bindings_and_reject_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.toml");
        fs::write(
            &legacy,
            "[routing]\nbrain = 'fast'\n[profiles.fast]\nadapter = 'deepseek-chat'\n",
        )
        .unwrap();
        let err = save_model_edit(
            &legacy,
            ModelEdit::Bind {
                role: "brain".into(),
                route: "disabled".into(),
            },
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("deskdive config migrate --preview")
        );

        let path = dir.path().join("deskdive.toml");
        fs::write(
            &path,
            "# keep top comment\nversion = 1\n[routing]\nbrain = \"disabled\"\n[control]\npacing = \"fast\" # keep control\n",
        )
        .unwrap();

        let p = ProviderConfig {
            kind: "openai-compat".into(),
            endpoint: Some("http://127.0.0.1:30000/v1".into()),
            model: Some("Qwen4".into()),
            credential_name: Some("work".into()),
            ..Default::default()
        };
        assert_eq!(
            save_model_edit(
                &path,
                ModelEdit::Add {
                    name: "local".into(),
                    provider: p.clone(),
                },
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidInput
        );
        let cfg = save_model_edit(
            &path,
            ModelEdit::Add {
                name: "local_sgl".into(),
                provider: p.clone(),
            },
        )
        .unwrap();
        assert_eq!(cfg.providers["local_sgl"].model.as_deref(), Some("Qwen4"));

        save_model_edit(
            &path,
            ModelEdit::Bind {
                role: "brain".into(),
                route: RoleRoute::WithModel {
                    provider: "local_sgl".into(),
                    model: "Qwen4-fast".into(),
                },
            },
        )
        .unwrap();
        let err = save_model_edit(
            &path,
            ModelEdit::Remove {
                name: "local_sgl".into(),
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let edited = ProviderConfig {
            kind: "gemini".into(),
            endpoint: Some("https://generativelanguage.googleapis.com".into()),
            ..Default::default()
        };
        let renamed = save_model_edit(
            &path,
            ModelEdit::Edit {
                original: "local_sgl".into(),
                name: "cloud".into(),
                provider: edited,
            },
        )
        .unwrap();
        assert_eq!(
            renamed.routing.brain,
            RoleRoute::WithModel {
                provider: "cloud".into(),
                model: "Qwen4-fast".into(),
            }
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep top comment") && text.contains("# keep control"));

        save_model_edit(
            &path,
            ModelEdit::Bind {
                role: "brain".into(),
                route: "disabled".into(),
            },
        )
        .unwrap();
        let removed = save_model_edit(
            &path,
            ModelEdit::Remove {
                name: "cloud".into(),
            },
        )
        .unwrap();
        assert!(!removed.providers.contains_key("cloud"));
    }

    #[test]
    fn runtime_patch_keeps_legacy_comments_and_table_routes_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let legacy = "# about the brain\n[routing]\nspeech='disabled'\nbrain='ds' # route\nmotor='direct'\nverify='os'\n# paid\n[profiles.ds]\nadapter = 'deepseek-chat' # preset\nmodel = 'deepseek-chat' # keep\n";
        let v1 = "version=1\n[routing]\ndecide = { provider = 'ds', model = 'deepseek-chat' } # override\n[providers.ds]\nkind = 'deepseek-chat'\n";
        for source in [legacy, v1] {
            fs::write(&path, source).unwrap();
            let original = AppConfig::from_file(&path).unwrap();
            save_runtime_settings_patch(
                &path,
                &RuntimeSettingsPatch {
                    mode: Some(crate::control::ExecutionMode::Guide),
                    ..Default::default()
                },
            )
            .unwrap();
            let actual = AppConfig::from_file(&path).unwrap();
            assert_eq!(actual.routing, original.routing);
            assert_eq!(actual.providers, original.providers);
            assert_eq!(
                actual.control.execution_mode,
                crate::control::ExecutionMode::Guide
            );
            let saved = fs::read_to_string(&path).unwrap();
            for line in source.lines().filter(|s| s.contains('#')) {
                assert!(saved.contains(&line.replace("adapter", "kind")), "{saved}");
            }
        }
    }

    #[test]
    fn flight_settings_round_trip_and_survive_other_edits() {
        use crate::config::FlightSettings;

        let app = AppConfig::from_toml_str("version = 1").unwrap();
        assert_eq!(app.flight, FlightSettings::default());
        assert!(!app.flight.enabled);
        // The section alone selects the current format.
        let mut app = AppConfig::from_toml_str("[flight]\nenabled = true").unwrap();
        assert!(app.flight.enabled && app.flight.save_images);
        assert_eq!(app.flight.max_bytes, 524_288_000);
        app.flight.denylist = vec!["Ledger Live".into()];
        app.flight.retention_days = 2;
        let saved = toml::to_string(&app).unwrap();
        assert_eq!(AppConfig::from_toml_str(&saved).unwrap(), app);
        for field in [
            "max_bytes = 0",
            "max_bytes = -1",
            "retention_days = 0",
            "denylist = [' ']",
            "enable = true",
        ] {
            let source = format!("[flight]\n{field}");
            assert!(AppConfig::from_toml_str(&source).is_err(), "{field}");
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let section = "[flight]\nenabled = true # tuning clicks\nretention_days = 3\n";
        fs::write(&path, format!("version = 1\n{section}")).unwrap();
        save_runtime_settings_patch(
            &path,
            &RuntimeSettingsPatch {
                motion_trail: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        save_model_edit(
            &path,
            ModelEdit::Bind {
                role: "brain".into(),
                route: "disabled".into(),
            },
        )
        .unwrap();
        save_recording_settings(&path, &RecordingSettings::default()).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains(section));
        let app = AppConfig::from_file(&path).unwrap();
        assert!(app.flight.enabled && app.ui.motion_trail);
        assert_eq!(app.flight.retention_days, 3);
    }

    #[test]
    fn recording_settings_save_preserves_comments_and_removes_cleared_options() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let source = "# top comment\nversion = 1\n[routing]\nbrain = 'disabled'\n# keep recording note\n[recording]\noutput_dir = '/tmp/old-rec' # path\ninclude_hud = true # overlay\nmax_disk_mb = 512 # cap\n";
        fs::write(&path, source).unwrap();
        let saved = save_recording_settings(
            &path,
            &RecordingSettings {
                output_dir: None,
                include_hud: false,
                max_disk_mb: None,
            },
        )
        .unwrap();
        assert_eq!(
            saved.recording,
            RecordingSettings {
                output_dir: None,
                include_hud: false,
                max_disk_mb: None,
            }
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# top comment"));
        assert!(text.contains("# keep recording note"));
        assert!(text.contains("# overlay"));
        assert!(!text.contains("output_dir"));
        assert!(!text.contains("max_disk_mb"));
    }
}
