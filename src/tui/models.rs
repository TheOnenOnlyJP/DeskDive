//! Saved routes and the shared setup / provider editor.
use super::*;
use crate::{
    config::{
        ModelEdit, PROVIDER_KINDS, ProbeStage, ProbeStatus, ProviderConfig, ProviderProbeResult,
        RoleRoute, SecretValue, effective_model_id, persist::save_model_edit,
    },
    models::{CapabilityRole as Role, Catalog, ModelError, WireProtocol},
};
use std::collections::BTreeMap;

// The catalog's localized duration verb, with the same unit in every locale.
const TIMEOUT: K = K::ActivityWait;

fn timeout_label(ui: Ui) -> String {
    format!("{} (s)", ui.text(TIMEOUT))
}

fn timeout_value(provider: &ProviderConfig, ui: Ui) -> String {
    provider
        .timeout_secs
        .map_or_else(|| ui.text(K::TuiDefault).into(), |n| n.to_string())
}

pub(super) const ROLES: [Role; 5] = [
    Role::Brain,
    Role::Decide,
    Role::Motor,
    Role::Verify,
    Role::Speech,
];
fn role_key(role: Role) -> K {
    match role {
        Role::Brain => K::RoleBrain,
        Role::Decide => K::RoleDecide,
        Role::Motor => K::RoleMotor,
        Role::Verify => K::RoleVerify,
        Role::Speech => K::RoleSpeech,
    }
}
pub(super) fn role_label(role: &str, ui: Ui) -> &'static str {
    let role = match role {
        "ground" | "vision" => Role::Motor,
        "asr" | "tts" => Role::Speech,
        "decider" => Role::Decide,
        other => Role::from_name(other).unwrap_or(Role::Brain),
    };
    ui.text(role_key(role))
}
pub(super) fn route_mut(cfg: &mut AppConfig, role: Role) -> &mut RoleRoute {
    match role {
        Role::Brain => &mut cfg.routing.brain,
        Role::Decide => &mut cfg.routing.decide,
        Role::Motor => &mut cfg.routing.motor,
        Role::Verify => &mut cfg.routing.verify,
        Role::Speech => &mut cfg.routing.speech,
    }
}
fn route(cfg: &AppConfig, role: Role) -> &RoleRoute {
    cfg.routing
        .iter()
        .find(|(name, _)| *name == role.as_str())
        .unwrap()
        .1
}
fn builtin(name: &str) -> Option<K> {
    Some(match name {
        "disabled" => K::RouteDisabled,
        "local" => K::RouteLocal,
        "direct" => K::RouteDirect,
        "uia" => K::RouteUia,
        "os" => K::RouteOs,
        "passthrough" => K::RoutePassthrough,
        _ => return None,
    })
}
fn provider_name(name: &str, ui: Ui) -> String {
    builtin(name).map_or_else(|| ui.safe(name), |k| ui.text(k).into())
}
fn destinations(cfg: &AppConfig, role: Role) -> Vec<String> {
    let mut names = match role {
        Role::Brain | Role::Speech => vec!["disabled"],
        Role::Motor if cfg!(target_os = "windows") => vec!["direct", "uia"],
        Role::Motor => vec!["direct"],
        Role::Verify => vec!["os", "disabled"],
        Role::Decide => vec!["local", "disabled"],
    };
    if role == Role::Speech
        && let Some(p) = cfg.providers.get(cfg.routing.brain.provider())
        && Catalog
            .resolve_provider(cfg.routing.brain.provider(), p, Role::Brain)
            .is_ok_and(|r| r.capabilities.duplex_audio)
    {
        names.push("passthrough")
    }
    names
        .into_iter()
        .map(String::from)
        .chain(
            cfg.providers
                .iter()
                .filter(|(_, p)| p.supports_role(role.as_str()))
                .map(|(name, _)| name.clone()),
        )
        .collect()
}
fn users(cfg: &AppConfig, name: &str) -> Vec<Role> {
    ROLES
        .into_iter()
        .filter(|&role| route(cfg, role).provider() == name)
        .collect()
}
const REALTIME: &str = "openai-realtime";
pub(super) fn kinds() -> Vec<&'static str> {
    PROVIDER_KINDS.into_iter().chain([REALTIME]).collect()
}
pub(super) fn protocol(kind: &str, ui: Ui) -> String {
    let keys = [
        K::ProtocolOpenAiCompat,
        K::ProtocolOpenAiResponses,
        K::ProtocolAnthropic,
        K::ProtocolDeepSeekChat,
        K::ProtocolGeminiLive,
        K::ProtocolGeminiHttp,
        K::ProtocolQwenRealtime,
        K::ProtocolOllama,
        K::ProtocolSglangOmni,
        K::ProtocolSystemOne,
        K::ProtocolOpenAiDecisions,
        K::ProtocolOpenAiTranscribe,
        K::ProtocolOpenAiGrounding,
        K::ProtocolVlaMsgpack,
        K::ProtocolUiaJev,
        K::ProtocolAggregate,
    ];
    if kind == REALTIME {
        return ui.text(K::ProtocolOpenAiRealtime).into();
    }
    if kind == "vlx" {
        return format!("{} / VLX", ui.text(K::ProtocolSystemOne));
    }
    ui.text(
        PROVIDER_KINDS
            .iter()
            .position(|&name| name == kind)
            .map_or(K::SetupCustom, |i| keys[i]),
    )
    .into()
}
fn kind_of(p: &ProviderConfig) -> &str {
    if p.protocol.is_none()
        && matches!(
            p.kind.as_str(),
            "sglang-omni" | "openai-grounding" | "deepseek-chat" | "deepseek"
        )
    {
        return if p.kind == "deepseek" {
            "deepseek-chat"
        } else {
            &p.kind
        };
    }
    Catalog
        .resolve_protocol(p)
        .map_or(p.kind.as_str(), |p| p.profile_adapter())
}
fn endpoint(p: &ProviderConfig) -> Option<String> {
    if let Some(ep) = &p.endpoint {
        return Some(ep.clone());
    }
    ROLES.into_iter().find_map(|role| {
        Catalog
            .resolve_provider(&p.kind, p, role)
            .ok()
            .map(|r| r.endpoint.0)
    })
}
fn thinking(p: &ProviderConfig) -> bool {
    match kind_of(p) {
        "deepseek-chat" | "ollama" | "sglang-omni" => true,
        "openai-compat" => endpoint(p)
            .and_then(|s| url::Url::parse(&s).ok())
            .is_some_and(|url| url.host_str() != Some("api.openai.com")),
        _ => false,
    }
}
fn thinking_key(value: Option<bool>) -> K {
    match value {
        Some(true) => K::TuiOn,
        Some(false) => K::TuiOff,
        None => K::TuiDefault,
    }
}
pub(super) fn credential(p: &ProviderConfig) -> Option<String> {
    p.credential_name
        .clone()
        .or_else(|| p.profile().credential_env().map(String::from))
}
fn attach_reference(p: &mut ProviderConfig) {
    if credential(p).is_none() {
        p.credential_name = Some(format!("DESKDIVE_{}", uuid::Uuid::new_v4().simple()))
    }
}
pub(super) fn source(store: &EnvFileStore, p: &ProviderConfig) -> K {
    match store.resolve(p) {
        Ok((_, SecretSource::EnvVar)) => K::TuiConfiguredEnv,
        Ok((_, SecretSource::CredentialsFile)) => K::TuiConfiguredFile,
        Ok((_, SecretSource::Keyless)) => K::ModelsKeyless,
        Err(ModelError::MissingEnv { .. }) => K::TuiMissing,
        Err(_) => K::ModelsKeyError,
    }
}
fn shared(cfg: &AppConfig, p: &ProviderConfig, exclude: &str) -> Vec<String> {
    let Some(reference) = credential(p) else {
        return vec![];
    };
    cfg.providers
        .iter()
        .filter(|(name, provider)| {
            name.as_str() != exclude && credential(provider).as_ref() == Some(&reference)
        })
        .map(|(name, _)| name.clone())
        .collect()
}
fn validate_endpoint(p: &ProviderConfig) -> Result<(), K> {
    let protocol = Catalog
        .resolve_protocol(p)
        .map_err(|_| K::ModelsInvalidRoute)?;
    let Some(ep) = endpoint(p) else {
        return Err(if protocol == WireProtocol::DashScopeRealtime {
            K::ModelsInvalidWorkspace
        } else {
            K::ModelsRequired
        });
    };
    let url = url::Url::parse(&ep).map_err(|_| K::ModelsInvalidEndpoint)?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !match protocol {
            WireProtocol::DashScopeRealtime
            | WireProtocol::GeminiLive
            | WireProtocol::OpenAiRealtime
            | WireProtocol::VlaMsgpack => matches!(url.scheme(), "ws" | "wss"),
            _ => matches!(url.scheme(), "http" | "https"),
        }
    {
        return Err(K::ModelsInvalidEndpoint);
    }
    Ok(())
}

#[derive(Default)]
enum Input {
    #[default]
    Browse,
    Choose(usize),
    Edit(Editor),
    Leave(usize),
}
#[derive(PartialEq)]
pub(super) enum FormEvent {
    Continue,
    Close,
    Save,
}
pub(super) struct ProviderForm {
    original: Option<String>,
    pub name: String,
    pub provider: ProviderConfig,
    pub secret: Option<SecretValue>,
    pub role: Role,
    selected: usize,
    input: Input,
    changed: bool,
    setup: bool,
    source: K,
    shared: Vec<String>,
}
impl ProviderForm {
    pub fn new(kind: &str, setup: bool) -> Self {
        let mut form = Self {
            original: None,
            name: kind.into(),
            provider: ProviderConfig::default(),
            secret: None,
            role: Role::Brain,
            selected: 0,
            input: Input::Browse,
            changed: false,
            setup,
            source: K::ModelsKeyless,
            shared: vec![],
        };
        form.set_kind(kind);
        form
    }
    fn set_kind(&mut self, kind: &str) {
        let p = &mut self.provider;
        if kind_of(p) != kind {
            p.kind = kind.into();
            p.protocol = (kind == "systemone").then(|| kind.into());
            if kind != "qwen-omni-realtime" {
                p.workspace_id = None;
                p.region = None
            } else {
                p.region.get_or_insert(QwenRegion::Beijing);
            }
            if !thinking(p) {
                p.thinking = None
            }
            if kind == "sglang-omni" {
                p.thinking.get_or_insert(false);
            }
            self.secret = None;
        }
        if let Some(eligible) = self.roles().first() {
            self.role = *eligible;
        }
    }
    fn roles(&self) -> Vec<Role> {
        ROLES
            .into_iter()
            .filter(|role| self.provider.supports_role(role.as_str()))
            .collect()
    }
    pub fn refresh_source(&mut self, store: &EnvFileStore, cfg: &AppConfig) {
        self.source = source(store, &self.provider);
        self.shared = shared(cfg, &self.provider, self.original.as_deref().unwrap_or(""));
    }
    fn fields(&self) -> Vec<K> {
        let mut fields = vec![
            K::ModelsName,
            K::ModelsProtocol,
            K::ModelsEndpoint,
            K::ModelsModelId,
        ];
        if thinking(&self.provider) {
            fields.push(K::ModelsThinking)
        }
        if kind_of(&self.provider) == "qwen-omni-realtime" {
            fields.extend([K::SetupDashscopeRegion, K::ModelsWorkspace])
        }
        if !self.setup {
            fields.push(TIMEOUT);
        }
        fields.push(K::ModelsApiKey);
        if self.setup && !self.provider.supports_role("brain") {
            fields.push(K::ModelsBind)
        }
        fields.push(K::TuiSave);
        fields
    }
    fn needs_model(&self) -> bool {
        self.original.is_none()
            && matches!(
                kind_of(&self.provider),
                "openai"
                    | "openai-compat"
                    | "openai-compatible"
                    | "openai-responses"
                    | "openai-realtime"
                    | "anthropic"
                    | "gemini-http"
                    | "ollama"
                    | "openai-transcribe"
                    | "openai-decisions"
                    | "cerebras"
                    | "sglang-omni"
                    | "openai-grounding"
            )
    }
    fn value(&self, field: K, ui: Ui) -> String {
        let p = &self.provider;
        match field {
            K::ModelsName => self.name.clone(),
            K::ModelsProtocol => protocol(kind_of(p), ui),
            K::ModelsEndpoint => endpoint(p).unwrap_or_default(),
            K::ModelsModelId => {
                if self.needs_model() {
                    p.model.clone().unwrap_or_default()
                } else {
                    effective_model_id(p).unwrap_or_default().into()
                }
            }
            K::ModelsThinking => ui.text(thinking_key(p.thinking)).into(),
            K::SetupDashscopeRegion => ui.text(region_key(p.region.unwrap_or_default())).into(),
            K::ModelsWorkspace => p.workspace_id.clone().unwrap_or_default(),
            TIMEOUT => timeout_value(p, ui),
            K::ModelsApiKey => {
                if self.secret.is_some() {
                    "********".into()
                } else {
                    ui.text(self.source).into()
                }
            }
            K::ModelsBind => ui.text(role_key(self.role)).into(),
            _ => String::new(),
        }
    }
    fn select(&mut self, key: K) {
        self.selected = index(&self.fields(), &key)
    }
    fn validate(&mut self, cfg: &AppConfig) -> Result<(), K> {
        if self.name.is_empty()
            || builtin(&self.name).is_some()
            || !self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            self.select(K::ModelsName);
            return Err(K::ModelsRequired);
        }
        if self.original.as_ref() != Some(&self.name) && cfg.providers.contains_key(&self.name) {
            self.select(K::ModelsName);
            return Err(K::ModelsNameTaken);
        }
        if let Err(k) = validate_endpoint(&self.provider) {
            self.select(if k == K::ModelsInvalidWorkspace {
                K::ModelsWorkspace
            } else {
                K::ModelsEndpoint
            });
            return Err(k);
        }
        if self.needs_model() && self.provider.model.is_none() {
            self.select(K::ModelsModelId);
            return Err(K::ModelsRequired);
        }
        if self.setup
            && self.secret.is_none()
            && matches!(self.source, K::TuiMissing | K::ModelsKeyError)
        {
            self.select(K::ModelsApiKey);
            return Err(self.source);
        }
        Ok(())
    }
    pub fn paste(&mut self, text: &str) {
        if let Input::Edit(editor) = &mut self.input {
            editor.insert(text);
        }
    }
    pub fn writing(&self) -> bool {
        matches!(self.input, Input::Edit(_))
    }
    pub fn handle(
        &mut self,
        key: KeyCode,
        ui: Ui,
        cfg: &AppConfig,
        store: &EnvFileStore,
        page: usize,
    ) -> Result<FormEvent, K> {
        use FormEvent::*;
        let fields = self.fields();
        let field = fields[self.selected];
        let roles = self.roles();
        let opts = kinds();
        match &mut self.input {
            Input::Edit(e) => match key {
                Esc => self.input = Input::Browse,
                Enter => {
                    let raw = e.value.trim();
                    let value = (!raw.is_empty()).then(|| raw.to_owned());
                    match field {
                        K::ModelsName => self.name = value.ok_or(K::ModelsRequired)?,
                        K::ModelsModelId => self.provider.model = value,
                        K::ModelsEndpoint => {
                            let mut draft = self.provider.clone();
                            draft.endpoint = value;
                            if draft.endpoint.is_some() {
                                validate_endpoint(&draft)?
                            }
                            if credential(&draft) != credential(&self.provider) {
                                self.secret = None
                            }
                            self.provider = draft;
                        }
                        K::ModelsWorkspace => self.provider.workspace_id = value,
                        TIMEOUT => {
                            self.provider.timeout_secs = if raw.is_empty() {
                                None
                            } else {
                                // TOML integers have a signed 64-bit range.
                                Some(
                                    raw.parse::<u64>()
                                        .ok()
                                        .filter(|&n| n > 0 && i64::try_from(n).is_ok())
                                        .ok_or(K::TuiSaveFailed)?,
                                )
                            };
                        }
                        K::ModelsApiKey => {
                            self.secret = Some(SecretValue::new(value.ok_or(K::ModelsKeyInvalid)?))
                        }
                        _ => {}
                    }
                    self.changed = true;
                    self.input = Input::Browse;
                    self.refresh_source(store, cfg);
                    self.select(field);
                }
                _ => e.key(key),
            },
            Input::Choose(i) => {
                let len = match field {
                    K::ModelsProtocol => opts.len(),
                    K::ModelsBind => roles.len(),
                    K::ModelsThinking => 3,
                    _ => 2,
                };
                if key == Esc {
                    self.input = Input::Browse
                } else if key == Enter {
                    let i = *i;
                    match field {
                        K::ModelsProtocol => self.set_kind(opts[i]),
                        K::ModelsBind => self.role = roles[i],
                        K::ModelsThinking => {
                            self.provider.thinking = [None, Some(true), Some(false)][i]
                        }
                        K::SetupDashscopeRegion => {
                            self.provider.region =
                                Some([QwenRegion::Beijing, QwenRegion::Singapore][i])
                        }
                        _ => {}
                    }
                    self.refresh_source(store, cfg);
                    self.changed = true;
                    self.input = Input::Browse;
                } else {
                    navigate(key, i, len, page);
                }
            }
            Input::Leave(i) => {
                if key == Esc {
                    self.input = Input::Browse
                } else if key == Enter {
                    let choice = *i;
                    self.input = Input::Browse;
                    if choice == 1 {
                        return Ok(Close);
                    }
                    if choice == 0 {
                        self.validate(cfg)?;
                        return Ok(Save);
                    }
                } else {
                    navigate(key, i, 3, page);
                }
            }
            Input::Browse => {
                if key == Esc {
                    if self.changed {
                        self.input = Input::Leave(2)
                    } else {
                        return Ok(Close);
                    }
                } else if key == Enter {
                    self.input = match field {
                        K::ModelsProtocol => Input::Choose(index(&opts, &kind_of(&self.provider))),
                        K::ModelsThinking => Input::Choose(index(
                            &[None, Some(true), Some(false)],
                            &self.provider.thinking,
                        )),
                        K::SetupDashscopeRegion => Input::Choose(usize::from(
                            self.provider.region == Some(QwenRegion::Singapore),
                        )),
                        K::ModelsBind => Input::Choose(index(&roles, &self.role)),
                        K::ModelsApiKey => Input::Edit(Editor::default()),
                        TIMEOUT if self.provider.timeout_secs.is_none() => {
                            Input::Edit(Editor::default())
                        }
                        K::TuiSave => {
                            self.validate(cfg)?;
                            return Ok(Save);
                        }
                        _ => Input::Edit(Editor::new(&self.value(field, ui))),
                    }
                } else {
                    navigate(key, &mut self.selected, fields.len(), page);
                }
            }
        }
        Ok(Continue)
    }
    pub fn prepared(&self) -> ProviderConfig {
        let mut p = self.provider.clone();
        if self.secret.is_some() {
            attach_reference(&mut p)
        }
        p
    }
    pub fn render(&self, page: &mut Page) {
        let ui = page.ui;
        let fields = self.fields();
        let field = fields[self.selected];
        match self.input {
            Input::Choose(i) => {
                let choices = match field {
                    K::ModelsProtocol => kinds()
                        .into_iter()
                        .map(|kind| protocol(kind, ui))
                        .collect::<Vec<_>>(),
                    K::ModelsThinking => [K::TuiDefault, K::TuiOn, K::TuiOff]
                        .map(|k| ui.text(k).into())
                        .to_vec(),
                    K::ModelsBind => self
                        .roles()
                        .into_iter()
                        .map(|r| ui.text(role_key(r)).into())
                        .collect(),
                    _ => [K::SetupRegionBeijing, K::SetupRegionSg]
                        .map(|k| ui.text(k).into())
                        .to_vec(),
                };
                page.menu(field, choices, i);
            }
            Input::Leave(i) => page.menu(
                K::TuiUnsaved,
                [K::TuiSave, K::TuiDiscard, K::TuiKeepEditing].map(|k| ui.text(k).into()),
                i,
            ),
            _ => {
                page.body.heading(ui.text(if self.original.is_some() {
                    K::ModelsEdit
                } else {
                    K::ModelsAdd
                }));
                page.body.blank();
                let timeout = timeout_label(ui);
                for (i, k) in fields.into_iter().enumerate() {
                    if k == K::TuiSave {
                        page.body.blank();
                        page.body.item(self.selected == i, ui.text(k));
                        continue;
                    }
                    let edit = match &self.input {
                        Input::Edit(e) if i == self.selected => Some(e),
                        _ => None,
                    };
                    page.body.field(
                        i == self.selected,
                        if k == TIMEOUT { &timeout } else { ui.text(k) },
                        &self.value(k, ui),
                        edit,
                        k == K::ModelsApiKey,
                        ui,
                    );
                    if k == K::ModelsApiKey && !self.shared.is_empty() {
                        page.body.push(format!(
                            "{} {}",
                            ui.text(K::ModelsKeyShared),
                            ui.safe(&self.shared.join(", "))
                        ))
                    }
                }
                if field == TIMEOUT {
                    page.notice = format!(">= 1 s    [ ]  {}", ui.text(K::TuiDefault));
                }
                if self.writing() {
                    page.hints.extend(EDIT_KEYS)
                } else {
                    page.hints.extend([SELECT, BACK, ("Tab", K::TuiMove)])
                }
            }
        }
    }
}

#[derive(Default)]
enum View {
    #[default]
    List,
    Detail(usize),
    Protocols(usize),
    Form(Box<ProviderForm>),
    Delete(usize),
    Key {
        selected: usize,
        stored: bool,
        editor: Option<Editor>,
        confirm: bool,
    },
    Roles(usize),
    Binding {
        role: Role,
        choices: Vec<String>,
        selected: usize,
        model: Option<String>,
        input: Input,
        field: usize,
    },
}
#[derive(Default)]
pub(super) struct Models {
    pub cfg: AppConfig,
    pub path: PathBuf,
    pub store: Option<EnvFileStore>,
    sources: BTreeMap<String, K>,
    selected: usize,
    view: View,
    scroll: Scroll,
    pub probing: Option<(String, Option<String>)>,
    results: BTreeMap<(String, Option<String>), ProviderProbeResult>,
}
const ACTIONS: [Hint; 6] = [
    ("e", K::ModelsEdit),
    ("k", K::ModelsApiKey),
    ("t", K::ProbeTest),
    ("b", K::ModelsBind),
    ("d", K::ModelsDelete),
    ("a", K::ModelsAdd),
];
impl Models {
    pub fn paste(&mut self, text: &str) {
        match &mut self.view {
            View::Form(form) => form.paste(text),
            View::Binding {
                input: Input::Edit(editor),
                ..
            }
            | View::Key {
                editor: Some(editor),
                ..
            } => editor.insert(text),
            _ => {}
        }
    }
    pub fn root(&self) -> bool {
        matches!(self.view, View::List)
    }
    pub fn set_config(&mut self, cfg: AppConfig) {
        self.sources = cfg
            .providers
            .iter()
            .map(|(name, p)| {
                (
                    name.clone(),
                    self.store
                        .as_ref()
                        .map_or(K::ModelsKeyError, |store| source(store, p)),
                )
            })
            .collect();
        self.cfg = cfg;
    }
    fn provider(&self) -> Option<&String> {
        self.cfg.providers.keys().nth(self.selected)
    }
    pub fn selected_uplink(&self) -> Option<&str> {
        let first = self.cfg.providers.len() + 1 + ROLES.len();
        self.cfg
            .uplinks
            .keys()
            .nth(self.selected.checked_sub(first)?)
            .map(String::as_str)
    }
    fn role(&self) -> Option<Role> {
        ROLES
            .get(self.selected.checked_sub(self.cfg.providers.len() + 1)?)
            .copied()
    }
    fn binding(&mut self, role: Role, suggest: Option<&str>) {
        let current = route(&self.cfg, role);
        let choices = destinations(&self.cfg, role);
        let selected = index(&choices, &suggest.unwrap_or(current.provider()).to_owned());
        let model = match current {
            RoleRoute::WithModel { provider, model } if provider == &choices[selected] => {
                Some(model.clone())
            }
            _ => None,
        };
        self.view = View::Binding {
            role,
            choices,
            selected,
            model,
            input: Input::Choose(selected),
            field: 0,
        };
    }
    fn save(&mut self, edit: ModelEdit) -> Result<(), K> {
        let disk = std::fs::read_to_string(&self.path).map_err(|_| K::TuiSaveFailed)?;
        if !crate::config::is_v1(&disk.parse().map_err(|_| K::TuiSaveFailed)?) {
            return Err(K::TuiMigrationRequired);
        }
        let latest = AppConfig::from_toml_str(&disk).map_err(|_| K::TuiSaveFailed)?;
        if latest.providers != self.cfg.providers || latest.routing != self.cfg.routing {
            self.set_config(latest);
            self.view = View::List;
            self.selected = 0;
            return Err(K::TuiConfigConflict);
        }
        let updated = save_model_edit(&self.path, edit).map_err(|e| match e.kind() {
            io::ErrorKind::InvalidInput => K::ModelsInvalidRoute,
            io::ErrorKind::PermissionDenied => K::TuiPermissionDenied,
            _ => K::TuiSaveFailed,
        })?;
        self.set_config(updated);
        self.view = View::List;
        self.probing = None;
        self.results.clear();
        Ok(())
    }
    fn commit_provider(&mut self) -> Result<K, K> {
        let View::Form(form) = &mut self.view else {
            unreachable!()
        };
        let provider = form.prepared();
        let name = form.name.clone();
        let added = form.original.is_none();
        let edit = if let Some(original) = &form.original {
            ModelEdit::Edit {
                original: original.clone(),
                name: name.clone(),
                provider: provider.clone(),
            }
        } else {
            ModelEdit::Add {
                name: name.clone(),
                provider: provider.clone(),
            }
        };
        let secret = form.secret.take();
        if let Err(k) = self.save(edit) {
            if let View::Form(form) = &mut self.view {
                form.secret = secret
            }
            return Err(k);
        }
        self.selected = self.cfg.providers.keys().position(|n| n == &name).unwrap();
        let changed_key = secret.is_some();
        if let Some(secret) = secret {
            self.write_key(&name, &provider, Some(secret))
                .map_err(|_| K::ModelsKeyPartial)?;
        }
        if added
            && let Some(role) = ROLES
                .into_iter()
                .find(|r| provider.supports_role(r.as_str()))
        {
            self.binding(role, Some(&name));
        }
        Ok(if changed_key {
            self.saved_key_notice(&name)
        } else {
            K::TuiSaved
        })
    }
    fn saved_key_notice(&self, name: &str) -> K {
        if self.sources.get(name) == Some(&K::TuiConfiguredEnv) {
            K::ModelsKeyOverride
        } else {
            K::TuiSaved
        }
    }
    fn write_key(
        &mut self,
        name: &str,
        p: &ProviderConfig,
        key: Option<SecretValue>,
    ) -> Result<(), K> {
        let store = self.store.as_ref().ok_or(K::ModelsKeyError)?;
        let reference = credential(p).ok_or(K::ModelsKeyError)?;
        match &key {
            Some(value) => store.store(&reference, value),
            None => store.remove(&reference),
        }
        .map_err(|_| K::ModelsKeyError)?;
        self.sources = self
            .cfg
            .providers
            .iter()
            .map(|(id, provider)| (id.clone(), source(store, provider)))
            .collect();
        self.view = View::List;
        self.results.retain(|(id, _), _| id != name);
        Ok(())
    }
    pub fn handle(
        &mut self,
        key: KeyCode,
        ui: Ui,
        page: usize,
        notice: &mut Option<K>,
    ) -> Result<Action, K> {
        let len = self.cfg.providers.len();
        let provider = self.provider().cloned();
        let role = self.role();
        let mut input = key;
        match &mut self.view {
            View::List => {
                if navigate(
                    key,
                    &mut self.selected,
                    len + 1 + ROLES.len() + self.cfg.uplinks.len(),
                    page,
                ) {
                    return Ok(Action::None);
                }
                if key == Enter {
                    if role.is_some() {
                        input = Char('b')
                    } else if self.selected == len {
                        input = Char('a')
                    } else if provider.is_some() {
                        self.view = View::Detail(0);
                        self.scroll.top.set(0)
                    }
                }
            }
            View::Detail(i) => {
                if key == Esc {
                    self.view = View::List
                } else if key == Enter {
                    input = Char(ACTIONS[*i].0.chars().next().unwrap())
                } else {
                    navigate(key, i, ACTIONS.len(), page);
                }
            }
            View::Protocols(i) => {
                if key == Esc {
                    self.view = View::List
                } else if key == Enter {
                    let mut form = ProviderForm::new(kinds()[*i], false);
                    let base = form.name.clone();
                    let mut suffix = 2;
                    while self.cfg.providers.contains_key(&form.name) {
                        form.name = format!("{base}-{suffix}");
                        suffix += 1
                    }
                    form.refresh_source(self.store.as_ref().ok_or(K::ModelsKeyError)?, &self.cfg);
                    self.view = View::Form(Box::new(form))
                } else {
                    navigate(key, i, kinds().len(), page);
                }
                return Ok(Action::None);
            }
            View::Form(form) => {
                match form.handle(
                    key,
                    ui,
                    &self.cfg,
                    self.store.as_ref().ok_or(K::ModelsKeyError)?,
                    page,
                )? {
                    FormEvent::Save => *notice = Some(self.commit_provider()?),
                    FormEvent::Close => self.view = View::List,
                    FormEvent::Continue => {}
                }
                return Ok(Action::None);
            }
            View::Roles(i) => {
                if key == Esc {
                    self.view = View::List
                } else if key == Enter {
                    let role = ROLES[*i];
                    self.binding(role, provider.as_deref())
                } else {
                    navigate(key, i, ROLES.len(), page);
                }
                return Ok(Action::None);
            }
            View::Binding {
                role,
                choices,
                selected,
                model,
                input,
                field,
            } => {
                let builtin = builtin(&choices[*selected]).is_some();
                match input {
                    Input::Choose(i) => {
                        if key == Esc {
                            self.view = View::List
                        } else if key == Enter {
                            if *selected != *i {
                                *model = None
                            }
                            *selected = *i;
                            *input = Input::Browse;
                            *field = 1;
                        } else {
                            navigate(key, i, choices.len(), page);
                        }
                    }
                    Input::Edit(e) => {
                        if key == Esc {
                            *input = Input::Browse
                        } else if key == Enter {
                            *model =
                                (!e.value.trim().is_empty()).then(|| e.value.trim().to_owned());
                            *field = 2;
                            *input = Input::Browse
                        } else {
                            e.key(key)
                        }
                    }
                    Input::Leave(i) => {
                        if key == Esc {
                            *input = Input::Browse
                        } else if key == Enter {
                            let i = *i;
                            *input = Input::Browse;
                            if i == 1 {
                                self.view = View::List
                            } else if i == 0 {
                                *field = if builtin { 1 } else { 2 };
                                return self.handle(Enter, ui, page, notice);
                            }
                        } else {
                            navigate(key, i, 3, page);
                        }
                    }
                    Input::Browse => {
                        let name = &choices[*selected];
                        let route = match model {
                            Some(m) if !builtin => RoleRoute::WithModel {
                                provider: name.clone(),
                                model: m.clone(),
                            },
                            _ => RoleRoute::Named(name.clone()),
                        };
                        if key == Esc {
                            if &route == self::route(&self.cfg, *role) {
                                self.view = View::List
                            } else {
                                *input = Input::Leave(2)
                            }
                        } else if key == Enter {
                            match *field {
                                0 => *input = Input::Choose(*selected),
                                1 if !builtin => {
                                    *input =
                                        Input::Edit(Editor::new(model.as_deref().unwrap_or("")))
                                }
                                _ => {
                                    if let Some(p) = self.cfg.providers.get(name) {
                                        let mut p = p.clone();
                                        if model.is_some() {
                                            p.model = model.clone()
                                        }
                                        validate_endpoint(&p)?;
                                    }
                                    let role = *role;
                                    self.save(ModelEdit::Bind {
                                        role: role.as_str().into(),
                                        route,
                                    })?;
                                    self.selected = len + 1 + index(&ROLES, &role);
                                    *notice = Some(K::TuiSaved);
                                }
                            }
                        } else {
                            navigate(key, field, if builtin { 2 } else { 3 }, page);
                        }
                    }
                }
                return Ok(Action::None);
            }
            View::Delete(i) => {
                let name = provider.unwrap();
                let used = users(&self.cfg, &name);
                if key == Esc || key == Enter && *i == 0 {
                    self.view = View::List
                } else if key == Enter {
                    if used.is_empty() {
                        self.save(ModelEdit::Remove { name })?;
                        self.selected = self
                            .selected
                            .min(self.cfg.providers.len().saturating_sub(1));
                        *notice = Some(K::TuiSaved)
                    } else {
                        let role = used[*i - 1];
                        self.binding(role, None)
                    }
                } else {
                    navigate(key, i, used.len().max(1) + 1, page);
                }
                return Ok(Action::None);
            }
            View::Key {
                selected,
                stored,
                editor,
                confirm,
            } => {
                let name = provider.unwrap();
                let mut p = self.cfg.providers[&name].clone();
                if let Some(e) = editor {
                    match key {
                        Esc => *editor = None,
                        Enter => {
                            if e.value.trim().is_empty() {
                                return Err(K::ModelsKeyInvalid);
                            }
                            let secret = SecretValue::new(e.value.trim());
                            let attach = credential(&p).is_none();
                            if attach {
                                attach_reference(&mut p);
                                self.save(ModelEdit::Edit {
                                    original: name.clone(),
                                    name: name.clone(),
                                    provider: p.clone(),
                                })?;
                            }
                            self.write_key(&name, &p, Some(secret))
                                .map_err(|k| if attach { K::ModelsKeyPartial } else { k })?;
                            *notice = Some(self.saved_key_notice(&name));
                        }
                        _ => e.key(key),
                    }
                } else if key == Esc {
                    self.view = View::List
                } else if key == Enter {
                    if *confirm {
                        if *selected == 1 {
                            self.write_key(&name, &p, None)?;
                            *notice = Some(if self.sources[&name] == K::TuiConfiguredEnv {
                                K::ModelsKeyOverride
                            } else {
                                K::ModelsKeyRemoved
                            });
                        } else {
                            self.view = View::List
                        }
                    } else if *selected == 0 {
                        *editor = Some(Editor::default())
                    } else {
                        *confirm = true;
                        *selected = 0
                    }
                } else {
                    navigate(key, selected, 1 + usize::from(*stored), page);
                }
                return Ok(Action::None);
            }
        }
        match input {
            Char('a') => self.view = View::Protocols(0),
            Char('b') => {
                if let Some(role) = role {
                    self.binding(role, None)
                } else {
                    self.view = View::Roles(0)
                }
            }
            Char('t') => {
                if self.probing.is_some() {
                    return Err(K::ProbeRunning);
                }
                let Some(target) = self.target() else {
                    return Err(K::ModelsInvalidRoute);
                };
                self.probing = Some(target.clone());
                return Ok(Action::Probe {
                    name: target.0,
                    role: target.1,
                });
            }
            _ => {
                if let Some(name) = provider {
                    let p = &self.cfg.providers[&name];
                    match input {
                        Char('e') => {
                            let mut form = ProviderForm::new(kind_of(p), false);
                            form.original = Some(name.clone());
                            form.name = name;
                            form.provider = p.clone();
                            form.refresh_source(
                                self.store.as_ref().ok_or(K::ModelsKeyError)?,
                                &self.cfg,
                            );
                            self.view = View::Form(Box::new(form))
                        }
                        Char('k') => {
                            let store = self.store.as_ref().ok_or(K::ModelsKeyError)?;
                            let stored = if let Some(reference) = credential(p) {
                                store
                                    .lookup(&reference)
                                    .map_err(|_| K::ModelsKeyError)?
                                    .is_some()
                            } else {
                                false
                            };
                            self.view = View::Key {
                                selected: 0,
                                stored,
                                editor: None,
                                confirm: false,
                            }
                        }
                        Char('d') => self.view = View::Delete(0),
                        _ => {}
                    }
                }
            }
        }
        Ok(Action::None)
    }
    fn target(&self) -> Option<(String, Option<String>)> {
        if let Some(name) = self.provider() {
            return Some((name.clone(), None));
        }
        let role = self.role()?;
        let name = route(&self.cfg, role).provider();
        self.cfg
            .providers
            .contains_key(name)
            .then(|| (name.into(), Some(role.as_str().into())))
    }
    pub fn probe_result(
        &mut self,
        name: String,
        role: Option<String>,
        result: ProviderProbeResult,
    ) {
        let target = (name, role);
        if self.probing.as_ref() == Some(&target) {
            self.probing = None;
            self.results.insert(target, result);
        }
    }
    fn probe_label(&self, ui: Ui) -> String {
        let Some(target) = self.target() else {
            return String::new();
        };
        if self.probing.as_ref() == Some(&target) {
            return ui.text(K::ProbeRunning).into();
        }
        let Some(r) = self.results.get(&target) else {
            return ui.text(K::ProbeScope).into();
        };
        let ms = r.latency_ms.unwrap_or_default().to_string();
        let mut result = match r.status {
            ProbeStatus::Ok => return ui.text(K::ProbeReachable).replace("{ms}", &ms),
            ProbeStatus::AuthRequired => ui.text(K::ProbeAuthRequired).into(),
            ProbeStatus::Failed => {
                if let Some(code) = r.http_status {
                    ui.text(K::ProbeStatus)
                        .replace("{status}", &code.to_string())
                } else {
                    ui.text(match r.stage {
                        ProbeStage::Dns => K::ProbeDns,
                        ProbeStage::Tcp => K::ProbeTcp,
                        ProbeStage::Tls => K::ProbeTls,
                        ProbeStage::Http => K::ProbeHttp,
                        ProbeStage::Websocket => K::ProbeWebSocket,
                        ProbeStage::Timeout => K::TuiTimedOut,
                        ProbeStage::Endpoint => K::ProbeUnsupported,
                    })
                    .to_owned()
                }
            }
        };
        if r.latency_ms.is_some() {
            result.push_str("   ");
            result.push_str(&ui.text(K::ProbeLatency).replace("{ms}", &ms))
        }
        result
    }
    pub fn saved_route(&self, ui: Ui, body: &mut Rows) {
        let brain = self.cfg.routing.brain.provider();
        if let Some(p) = self.cfg.providers.get(brain) {
            body.push(format!(
                "{}   {} / {}",
                ui.text(K::RoleBrain),
                ui.safe(brain),
                ui.safe(effective(&self.cfg, Role::Brain, p))
            ));
            if let Some(key) = self.sources.get(brain) {
                body.push(format!("{}   {}", ui.text(K::ModelsApiKey), ui.text(*key)))
            }
        } else {
            body.push(format!("[2] {}", ui.text(K::LiveNeedsModel)))
        }
    }
    fn details(&self, body: &mut Rows, ui: Ui) {
        let t = |k| ui.text(k);
        let Some((name, _)) = self.target() else {
            if let Some(role) = self.role() {
                body.heading(t(role_key(role)));
                body.push(provider_name(route(&self.cfg, role).provider(), ui))
            } else if self.cfg.providers.is_empty() {
                body.push(t(K::SetupModelLater))
            }
            return;
        };
        let p = &self.cfg.providers[&name];
        body.heading(ui.safe(&name));
        body.push(protocol(kind_of(p), ui));
        body.blank();
        let mut p = p.clone();
        let role = self.role();
        let model_display = if let Some(role) = role {
            let r = route(&self.cfg, role);
            if let RoleRoute::WithModel { model, .. } = r {
                p.model = Some(model.clone());
                body.push(t(K::ModelsOverride))
            } else {
                body.push(t(K::ModelsInherit))
            }
            effective_model_id(&p).map(String::from)
        } else if let Some(model) = p.model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            Some(model.to_owned())
        } else if users(&self.cfg, &name)
            .into_iter()
            .any(|r| matches!(route(&self.cfg, r), RoleRoute::WithModel { .. }))
        {
            Some(t(K::ModelsOverride).into())
        } else {
            None
        };
        for (k, value) in [
            (K::ModelsEndpoint, endpoint(&p)),
            (K::ModelsModelId, model_display),
            (
                K::ModelsThinking,
                thinking(&p).then(|| t(thinking_key(p.thinking)).into()),
            ),
            (
                K::SetupDashscopeRegion,
                p.region.map(|r| t(region_key(r)).into()),
            ),
            (K::ModelsWorkspace, p.workspace_id.clone()),
            (
                K::ModelsApiKey,
                self.sources.get(&name).map(|k| t(*k).into()),
            ),
        ] {
            if let Some(v) = value {
                body.field(false, t(k), &v, None, false, ui)
            }
        }
        body.field(
            false,
            &timeout_label(ui),
            &timeout_value(&p, ui),
            None,
            false,
            ui,
        );
        body.blank();
        body.push(self.probe_label(ui));
        let used = users(&self.cfg, &name);
        if !used.is_empty() {
            body.blank();
            body.heading(t(K::ModelsUsedBy))
        }
        for role in used {
            body.field(
                false,
                t(role_key(role)),
                effective(&self.cfg, role, &self.cfg.providers[&name]),
                None,
                false,
                ui,
            )
        }
    }
    pub fn render<'a>(
        &'a self,
        page: &mut Page,
        base: &'a Scroll,
        uplink: Option<&UplinkJob>,
    ) -> &'a Scroll {
        let ui = page.ui;
        let t = |k| ui.text(k);
        let name = self.provider().map_or("", String::as_str);
        match &self.view {
            View::List => {
                page.split();
                let body = &mut page.body;
                let n = self.cfg.providers.len();
                body.heading(t(K::ModelsProviders));
                for (i, name) in self.cfg.providers.keys().enumerate() {
                    let source = t(self.sources[name]);
                    let name = ui.safe(name);
                    let gap = body.width.saturating_sub(name.width() + source.width() + 2);
                    if gap >= 2 {
                        body.item(
                            i == self.selected,
                            format!("{name}{}{source}", " ".repeat(gap)),
                        );
                    } else {
                        body.item(i == self.selected, name);
                        body.push(format!("  {source}"));
                    }
                }
                body.item(self.selected == n, format!("a  {}", t(K::ModelsAdd)));
                body.blank();
                body.heading(t(K::ModelsRoles));
                for (i, role) in ROLES.into_iter().enumerate() {
                    let r = route(&self.cfg, role);
                    let mut value = provider_name(r.provider(), ui);
                    if let Some(p) = self.cfg.providers.get(r.provider()) {
                        let id = effective(&self.cfg, role, p);
                        if !id.is_empty() {
                            value.push_str(" / ");
                            value.push_str(&ui.safe(id))
                        }
                    }
                    body.field(
                        self.selected == n + 1 + i,
                        t(role_key(role)),
                        &value,
                        None,
                        false,
                        ui,
                    )
                }
                if !self.cfg.uplinks.is_empty() {
                    body.blank();
                    body.heading(t(K::ModelsUplinks));
                    for (i, (name, u)) in self.cfg.uplinks.iter().enumerate() {
                        let selected = self.selected == n + 1 + ROLES.len() + i;
                        body.item(
                            selected,
                            format!(
                                "{}    {}",
                                ui.safe(name),
                                t(if u.enabled { K::TuiOn } else { K::TuiOff })
                            ),
                        );
                        if selected && let Some(job) = uplink.filter(|job| job.name == *name) {
                            if let Some(detail) = &mut page.detail {
                                detail.heading(ui.safe(name));
                                detail.blank();
                                job.render(detail, ui);
                            } else {
                                job.render(body, ui);
                                body.focus = body.lines.len().checked_sub(1);
                            }
                        }
                    }
                }
                if self.selected_uplink().is_some() {
                    page.hints
                        .extend([("a", K::ModelsAdd), ("b", K::ModelsBind)]);
                    return base;
                } else if let Some(detail) = &mut page.detail {
                    self.details(detail, ui)
                } else if let Some((name, _)) = self.target() {
                    let mut p = self.cfg.providers[&name].clone();
                    if let Some(role) = self.role()
                        && let RoleRoute::WithModel { model, .. } = route(&self.cfg, role)
                    {
                        p.model = Some(model.clone());
                    }
                    let address = endpoint(&p).unwrap_or_default();
                    let host = url::Url::parse(&address)
                        .ok()
                        .map(|url| {
                            url[url::Position::BeforeHost..url::Position::AfterPort].to_owned()
                        })
                        .unwrap_or_default();
                    page.notice = format!("{}   {}", ui.safe(&host), self.probe_label(ui));
                }
                if self.provider().is_some() {
                    page.hints.push(("Enter", K::TuiDetails));
                    page.hints.extend(ACTIONS)
                } else {
                    page.hints
                        .extend([SELECT, ("a", K::ModelsAdd), ("b", K::ModelsBind)]);
                    if self.target().is_some() {
                        page.hints.push(("t", K::ProbeTest))
                    }
                }
                return base;
            }
            View::Detail(selected) => {
                self.details(&mut page.body, ui);
                page.body.blank();
                for (i, (key, k)) in ACTIONS.into_iter().enumerate() {
                    page.body.item(i == *selected, format!("{key}  {}", t(k)))
                }
                page.hints.extend([SELECT, BACK])
            }
            View::Protocols(i) => page.menu(
                K::ModelsProtocol,
                kinds().into_iter().map(|kind| protocol(kind, ui)),
                *i,
            ),
            View::Form(form) => form.render(page),
            View::Roles(i) => page.menu(K::ModelsBind, ROLES.map(|r| t(role_key(r)).into()), *i),
            View::Delete(i) => {
                let used = users(&self.cfg, name);
                page.body
                    .heading(t(K::ModelsDeletePrompt).replace("{name}", &ui.safe(name)));
                page.body.blank();
                page.body.item(*i == 0, t(K::Cancel));
                if used.is_empty() {
                    page.body.item(*i == 1, t(K::ModelsDelete))
                } else {
                    page.notice = t(K::ModelsInUse).into();
                    for (j, role) in used.into_iter().enumerate() {
                        page.body.item(*i == j + 1, t(role_key(role)))
                    }
                }
                page.hints.extend([SELECT, BACK])
            }
            View::Key {
                selected,
                stored,
                editor,
                confirm,
            } => {
                page.body
                    .heading(format!("{}   /   {}", ui.safe(name), t(K::ModelsApiKey)));
                page.body.push(t(self.sources[name]));
                let shared = shared(&self.cfg, &self.cfg.providers[name], name);
                if !shared.is_empty() {
                    page.body.push(format!(
                        "{} {}",
                        t(K::ModelsKeyShared),
                        ui.safe(&shared.join(", "))
                    ))
                }
                if self.sources[name] == K::TuiConfiguredEnv {
                    page.body.push(t(K::ModelsKeyOverride))
                }
                page.body.blank();
                if let Some(e) = editor {
                    page.body
                        .field(true, t(K::ModelsApiKey), "", Some(e), true, ui);
                    page.hints.extend(EDIT_KEYS)
                } else {
                    page.body.item(
                        *selected == 0,
                        t(if *confirm {
                            K::Cancel
                        } else if *stored {
                            K::ModelsKeyReplace
                        } else {
                            K::ModelsKeySet
                        }),
                    );
                    if *stored {
                        page.body.item(*selected == 1, t(K::ModelsKeyRemove))
                    }
                    page.hints.extend([SELECT, BACK])
                }
            }
            View::Binding {
                role,
                choices,
                selected,
                model,
                input,
                field,
            } => {
                let name = &choices[*selected];
                match input {
                    Input::Choose(i) => page.menu(
                        role_key(*role),
                        choices.iter().map(|name| provider_name(name, ui)),
                        *i,
                    ),
                    Input::Leave(i) => page.menu(
                        K::TuiUnsaved,
                        [K::TuiSave, K::TuiDiscard, K::TuiKeepEditing].map(|k| t(k).into()),
                        *i,
                    ),
                    _ => {
                        page.body.heading(t(role_key(*role)));
                        page.body.blank();
                        page.body.field(
                            *field == 0,
                            t(K::CliProvider),
                            &provider_name(name, ui),
                            None,
                            false,
                            ui,
                        );
                        if let Some(p) = self.cfg.providers.get(name) {
                            let editor = if let Input::Edit(e) = input {
                                Some(e)
                            } else {
                                None
                            };
                            let value = model.clone().unwrap_or_else(|| {
                                format!(
                                    "{}   {}",
                                    t(K::ModelsInherit),
                                    effective_model_id(p).unwrap_or_default()
                                )
                            });
                            page.body.field(
                                *field == 1,
                                t(K::ModelsOverride),
                                &value,
                                editor,
                                false,
                                ui,
                            );
                        }
                        page.body.blank();
                        page.body.item(
                            *field == if builtin(name).is_some() { 1 } else { 2 },
                            t(K::TuiSave),
                        );
                        if matches!(input, Input::Edit(_)) {
                            page.hints.extend(EDIT_KEYS)
                        } else {
                            page.hints.extend([SELECT, BACK])
                        }
                    }
                }
            }
        }
        &self.scroll
    }
}
fn effective<'a>(cfg: &'a AppConfig, role: Role, p: &'a ProviderConfig) -> &'a str {
    match route(cfg, role) {
        RoleRoute::WithModel { model, .. } => model,
        _ => effective_model_id(p).unwrap_or_default(),
    }
}
