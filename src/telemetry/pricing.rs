use crate::{
    config::ProviderConfig,
    models::{CapabilityRole, Catalog, EnginePresetId, brain::Usage},
};

/// Historical records carry a preset ID and model, without an endpoint.
/// Route admission uses the actual disclosure tier from RoutePlan.
pub fn quote_micro_usd(provider: &str, model: &str, usage: &Usage) -> Option<u64> {
    let kind = match provider {
        "local" => return Some(0),
        "deepseek-reasoner" => "deepseek",
        "qwen" | "qwen3.8-omni-flash-realtime" => "qwen-omni-realtime",
        other => other,
    };
    let engine = EnginePresetId::from_kind(kind);
    if engine.is_known_local_engine() {
        return Some(0);
    }
    let role = match kind {
        "openai-transcribe" | "openai-transcription" | "openai-stt" => CapabilityRole::Speech,
        "openai-grounding" | "uia-jev" => CapabilityRole::Motor,
        "openai-decisions" => CapabilityRole::Decide,
        _ => CapabilityRole::Brain,
    };
    let mut provider = ProviderConfig {
        kind: kind.into(),
        ..Default::default()
    };
    // A ledger record has no workspace ID. Resolve the preset's regional
    // origin before looking up the model, without validating a live connection.
    if engine == EnginePresetId::Qwen {
        provider.endpoint = provider.profile().endpoint;
    }
    provider.model = Some(model.into());
    let route = Catalog::builtin()
        .resolve_provider(kind, &provider, role)
        .ok()?;
    Some(route.tariff?.quote_micro_usd(usage))
}

pub fn format_cost(known_micro_usd: u64, has_unknown: bool) -> String {
    if has_unknown && known_micro_usd == 0 {
        return "Unknown".into();
    }
    let suffix = if has_unknown { " + Unknown" } else { "" };
    format!(
        "${}.{:06}{suffix}",
        known_micro_usd / 1_000_000,
        known_micro_usd % 1_000_000
    )
}
