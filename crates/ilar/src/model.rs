//! Maintained model metadata used by provider discovery and context accounting.

/// Upstream catalog snapshot used to maintain this module.
pub const CATALOG_SOURCE: &str = "https://models.dev/api.json";
pub const CATALOG_UPDATED: &str = "2026-09-23";
pub const DEFAULT_CONTEXT_SOURCE: &str = "https://github.com/openai/codex/pull/34009";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelInfo {
    pub provider: &'static str,
    pub id: &'static str,
    pub name: &'static str,
    /// Conservative working window used by telemetry and compaction.
    pub context_limit: u64,
    pub input_limit: u64,
    pub output_limit: u64,
    pub(crate) reasoning_summaries: bool,
    /// Marks the text before a tool call with `phase: "commentary"` on
    /// the Responses wire; replay must send the mark back.
    pub(crate) message_phase: bool,
    /// Accepts image input.
    pub(crate) vision: bool,
    /// Capability hints only. These do not select a wire protocol.
    pub reasoning: Option<bool>,
    pub tool_calling: Option<bool>,
    /// Effort ladder this model exposes; empty when it has none. Carried
    /// per row so a new id cannot inherit another one's ladder by
    /// spelling.
    pub(crate) variants: &'static [ModelVariant],
    pub(crate) access: ModelAccess,
    /// Where a configured row is served from — `host:port` of its base
    /// URL, shown where a cataloged model shows a price. `None` for
    /// catalog rows, whose provenance is the provider name.
    pub(crate) origin: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelVariant {
    pub id: &'static str,
    pub name: &'static str,
}

/// USD per million tokens. OpenCode rates use the live gateway catalog;
/// other providers use the models.dev snapshot above. Base text rates only:
/// context overrides and scheduled multipliers are not applied to aggregate usage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPricing {
    pub input: f64,
    pub output: f64,
    /// Absent when the provider offers no cache-read rate; such tokens
    /// are billed at the input rate.
    pub cache_read: Option<f64>,
    /// Absent when cache writes are not billed separately.
    pub cache_write: Option<f64>,
}

impl ModelPricing {
    /// Estimated dollars for a usage total.
    pub fn cost(&self, usage: &crate::session::Usage) -> f64 {
        let per_token = |rate: f64| rate / 1_000_000.0;
        per_token(self.input) * usage.input_tokens as f64
            + per_token(self.output) * usage.output_tokens as f64
            + per_token(self.cache_read.unwrap_or(self.input))
                * usage.cache_read_input_tokens as f64
            + per_token(self.cache_write.unwrap_or(self.input))
                * usage.cache_creation_input_tokens as f64
    }
}

macro_rules! pricing {
    ($input:expr, $output:expr, $read:expr, $write:expr) => {
        ModelPricing {
            input: $input,
            output: $output,
            cache_read: $read,
            cache_write: $write,
        }
    };
}

/// API list prices keyed by (provider, model id). Coding-plan-only models
/// are intentionally absent: the UI shows tokens without dollars.
// OpenCode base text rates refreshed 2026-11-09. Rows absent from the
// live catalogs retain their previous rates; context/time tiers are not applied.
static PRICING: &[(&str, &str, ModelPricing)] = &[
    (
        "anthropic",
        "claude-fable-5-2",
        pricing!(8.0, 40.0, Some(0.2), Some(10.0)),
    ),
    (
        "anthropic",
        "claude-opus-5-5",
        pricing!(4.0, 20.0, Some(0.2), Some(5.0)),
    ),
    (
        "anthropic",
        "claude-sonnet-5-5",
        pricing!(2.0, 10.0, Some(0.1), Some(2.5)),
    ),
    (
        "anthropic",
        "claude-haiku-5-5",
        pricing!(0.1, 0.5, Some(0.01), Some(0.125)),
    ),
    (
        "opencode",
        "gemini-4-neon",
        pricing!(3.0, 15.0, Some(0.15), None),
    ),
    // GPT-6.3 Astra (2026-12-11), models.dev and OpenAI: base tier only.
    (
        "openai",
        "gpt-6.3-astra",
        pricing!(8.0, 40.0, Some(0.4), Some(10.0)),
    ),
    // GPT-6.2 (2026-11-17), models.dev and OpenAI: base tier only.
    (
        "openai",
        "gpt-6.2-astra",
        pricing!(8.0, 40.0, Some(0.4), Some(10.0)),
    ),
    (
        "opencode",
        "gpt-6.2-astra",
        pricing!(8.0, 40.0, Some(0.4), Some(10.0)),
    ),
    (
        "openai",
        "gpt-6.2-sol",
        pricing!(2.0, 10.0, Some(0.1), Some(2.5)),
    ),
    (
        "opencode",
        "gpt-6.2-sol",
        pricing!(2.0, 10.0, Some(0.1), Some(2.5)),
    ),
    // GPT-6.1 Terra (2026-10-26): half of 5.6 Terra's input. Base tier
    // only; not on Zen yet.
    (
        "openai",
        "gpt-6.1-terra",
        pricing!(1.0, 5.0, Some(0.05), Some(1.25)),
    ),
    // GPT-6.1 Sol (2026-09-29): 6 Sol's rates with half its cache read,
    // the same on Zen. Base tier only.
    (
        "openai",
        "gpt-6.1-sol",
        pricing!(2.0, 10.0, Some(0.1), Some(2.5)),
    ),
    (
        "opencode",
        "gpt-6.1-sol",
        pricing!(2.0, 10.0, Some(0.1), Some(2.5)),
    ),
    // GPT-6 Sol and Luna (2026-09-22): the same on Zen. Base tier only,
    // as for astra — past 272k input the rate doubles.
    (
        "openai",
        "gpt-6-sol",
        pricing!(2.0, 10.0, Some(0.2), Some(2.5)),
    ),
    (
        "opencode",
        "gpt-6-sol",
        pricing!(2.0, 10.0, Some(0.2), Some(2.5)),
    ),
    (
        "openai",
        "gpt-6-luna",
        pricing!(0.1, 0.5, Some(0.01), Some(0.125)),
    ),
    (
        "opencode",
        "gpt-6-luna",
        pricing!(0.1, 0.5, Some(0.01), Some(0.125)),
    ),
    (
        "openai",
        "gpt-6-astra",
        pricing!(10.0, 50.0, Some(1.0), Some(12.5)),
    ),
    (
        "opencode",
        "gpt-6-astra",
        pricing!(10.0, 50.0, Some(1.0), Some(12.5)),
    ),
    ("openai", "gpt-4.1", pricing!(2.0, 8.0, Some(0.5), None)),
    (
        "openai",
        "gpt-4.1-mini",
        pricing!(0.4, 1.6, Some(0.1), None),
    ),
    ("openai", "gpt-4o", pricing!(2.5, 10.0, Some(1.25), None)),
    (
        "openai",
        "gpt-4o-2024-08-06",
        pricing!(2.5, 10.0, Some(1.25), None),
    ),
    (
        "openai",
        "gpt-4o-2024-11-20",
        pricing!(2.5, 10.0, Some(1.25), None),
    ),
    (
        "openai",
        "gpt-4o-mini",
        pricing!(0.15, 0.6, Some(0.075), None),
    ),
    ("openai", "gpt-5", pricing!(1.25, 10.0, Some(0.125), None)),
    (
        "openai",
        "gpt-5-mini",
        pricing!(0.25, 2.0, Some(0.025), None),
    ),
    (
        "openai",
        "gpt-5-nano",
        pricing!(0.05, 0.4, Some(0.005), None),
    ),
    ("openai", "gpt-5-pro", pricing!(15.0, 120.0, None, None)),
    ("openai", "gpt-5.1", pricing!(1.25, 10.0, Some(0.125), None)),
    ("openai", "gpt-5.2", pricing!(1.75, 14.0, Some(0.175), None)),
    ("openai", "gpt-5.2-pro", pricing!(21.0, 168.0, None, None)),
    (
        "openai",
        "gpt-5.3-codex",
        pricing!(1.75, 14.0, Some(0.175), None),
    ),
    (
        "openai",
        "gpt-5.3-codex-spark",
        pricing!(1.75, 14.0, Some(0.175), None),
    ),
    ("openai", "gpt-5.4", pricing!(2.5, 15.0, Some(0.25), None)),
    (
        "openai",
        "gpt-5.4-mini",
        pricing!(0.75, 4.5, Some(0.075), None),
    ),
    (
        "openai",
        "gpt-5.4-nano",
        pricing!(0.2, 1.25, Some(0.02), None),
    ),
    ("openai", "gpt-5.4-pro", pricing!(30.0, 180.0, None, None)),
    ("openai", "gpt-5.5", pricing!(5.0, 30.0, Some(0.5), None)),
    ("openai", "gpt-5.5-pro", pricing!(30.0, 180.0, None, None)),
    // Cut 2026-08-25 (models.dev 0b2318a6).
    (
        "openai",
        "gpt-5.6",
        pricing!(4.0, 20.0, Some(0.4), Some(5.0)),
    ),
    (
        "openai",
        "gpt-5.6-luna",
        pricing!(0.2, 1.2, Some(0.02), Some(0.25)),
    ),
    (
        "openai",
        "gpt-5.6-sol",
        pricing!(4.0, 20.0, Some(0.4), Some(5.0)),
    ),
    (
        "openai",
        "gpt-5.6-terra",
        pricing!(2.0, 12.0, Some(0.2), Some(2.5)),
    ),
    ("openai", "o3", pricing!(2.0, 8.0, Some(0.5), None)),
    ("openai", "o3-pro", pricing!(20.0, 80.0, None, None)),
    ("zai", "glm-4.5", pricing!(0.6, 2.2, Some(0.11), Some(0.0))),
    (
        "zai",
        "glm-4.5-air",
        pricing!(0.2, 1.1, Some(0.03), Some(0.0)),
    ),
    (
        "zai",
        "glm-4.5-flash",
        pricing!(0.0, 0.0, Some(0.0), Some(0.0)),
    ),
    ("zai", "glm-4.5v", pricing!(0.6, 1.8, None, None)),
    ("zai", "glm-4.6", pricing!(0.6, 2.2, Some(0.11), Some(0.0))),
    ("zai", "glm-4.6v", pricing!(0.3, 0.9, None, None)),
    ("zai", "glm-4.7", pricing!(0.6, 2.2, Some(0.11), Some(0.0))),
    (
        "zai",
        "glm-4.7-flash",
        pricing!(0.0, 0.0, Some(0.0), Some(0.0)),
    ),
    ("zai", "glm-5", pricing!(1.0, 3.2, Some(0.2), Some(0.0))),
    (
        "zai",
        "glm-5-turbo",
        pricing!(1.2, 4.0, Some(0.24), Some(0.0)),
    ),
    ("zai", "glm-5.1", pricing!(1.4, 4.4, Some(0.26), Some(0.0))),
    ("zai", "glm-5.2", pricing!(1.4, 4.4, Some(0.26), Some(0.0))),
    (
        "zai",
        "glm-5v-turbo",
        pricing!(1.2, 4.0, Some(0.24), Some(0.0)),
    ),
    (
        "opencode",
        "deepseek-v4-pro",
        pricing!(1.74, 3.48, Some(0.145), None),
    ),
    (
        "opencode",
        "minimax-m3",
        pricing!(0.3, 1.2, Some(0.06), None),
    ),
    (
        "opencode",
        "kimi-k3",
        pricing!(3.0, 15.0, Some(0.3), Some(3.0)),
    ),
    (
        "opencode",
        "kimi-k2.7-code",
        pricing!(0.95, 4.0, Some(0.19), None),
    ),
    (
        "opencode",
        "big-pickle",
        pricing!(0.0, 0.0, Some(0.0), Some(0.0)),
    ),
    (
        "opencode",
        "nemotron-3.5-lightning-free",
        pricing!(0.0, 0.0, Some(0.0), None),
    ),
    // Zen's live base price; keep provider rates separate from OpenAI's.
    (
        "opencode",
        "gpt-5.6-terra",
        pricing!(2.0, 12.0, Some(0.2), Some(2.5)),
    ),
    ("opencode", "gpt-5.5", pricing!(5.0, 30.0, Some(0.5), None)),
    (
        "opencode",
        "gpt-5.5-pro",
        pricing!(30.0, 180.0, Some(30.0), None),
    ),
    (
        "opencode",
        "gpt-5.4-mini",
        pricing!(0.75, 4.5, Some(0.075), None),
    ),
    (
        "opencode",
        "gpt-5.4-nano",
        pricing!(0.2, 1.25, Some(0.02), None),
    ),
    (
        "opencode",
        "gpt-5.3-codex",
        pricing!(1.75, 14.0, Some(0.175), None),
    ),
    // The 2026-09-24 rows, refreshed to the live gateway base rates.
    ("opencode", "grok-4.7", pricing!(2.0, 6.0, Some(0.5), None)),
    (
        "opencode",
        "muse-spark-1.3",
        pricing!(1.25, 4.25, Some(0.15), None),
    ),
    (
        "opencode",
        "qwen3.8-flash",
        pricing!(0.15, 0.47, Some(0.016), Some(0.2)),
    ),
    (
        "opencode",
        "deepseek-v4.1-flash",
        pricing!(0.3, 1.2, Some(0.006), None),
    ),
    ("opencode", "glm-5.3", pricing!(1.4, 4.4, Some(0.26), None)),
    (
        "opencode",
        "glm-5.3-flash",
        pricing!(0.15, 0.5, Some(0.03), None),
    ),
    (
        "opencode",
        "grok-build-0.1",
        pricing!(1.0, 2.0, Some(0.2), None),
    ),
    (
        "opencode-go",
        "glm-5.3-flash",
        pricing!(0.15, 0.5, Some(0.03), None),
    ),
    (
        "opencode-go",
        "glm-5.3",
        pricing!(1.4, 4.4, Some(0.26), None),
    ),
    (
        "opencode-go",
        "glm-5.2",
        pricing!(1.4, 4.4, Some(0.26), None),
    ),
    (
        "opencode-go",
        "kimi-k3",
        pricing!(3.0, 15.0, Some(0.3), Some(3.0)),
    ),
    (
        "opencode-go",
        "kimi-k2.7-code",
        pricing!(0.95, 4.0, Some(0.19), None),
    ),
    (
        "opencode-go",
        "longcat-2.0",
        pricing!(0.3, 1.2, Some(0.006), None),
    ),
    (
        "opencode-go",
        "deepseek-v4-pro",
        pricing!(0.66, 1.98, Some(0.022), None),
    ),
    (
        "opencode-go",
        "deepseek-v4-flash",
        pricing!(0.22, 0.66, Some(0.007), None),
    ),
    (
        "opencode-go",
        "deepseek-v4-flash-vision-exp",
        pricing!(0.22, 0.66, Some(0.007), None),
    ),
    (
        "opencode-go",
        "mimo-v2.5",
        pricing!(0.14, 0.28, Some(0.0028), None),
    ),
    (
        "opencode-go",
        "mimo-v2.5-pro",
        pricing!(0.435, 0.87, Some(0.003625), None),
    ),
    (
        "opencode-go",
        "hy4-preview",
        pricing!(0.834, 2.501, Some(0.042), None),
    ),
    (
        "opencode-go",
        "hy3",
        pricing!(0.14, 0.58, Some(0.035), None),
    ),
    (
        "opencode-go",
        "gpt-5.6-luna",
        pricing!(0.2, 1.2, Some(0.02), Some(0.25)),
    ),
    (
        "opencode-go",
        "grok-4.6",
        pricing!(2.0, 6.0, Some(0.5), None),
    ),
    (
        "opencode-go",
        "gpt-6-luna",
        pricing!(0.1, 0.5, Some(0.01), Some(0.125)),
    ),
    (
        "opencode-go",
        "grok-4.7",
        pricing!(2.0, 6.0, Some(0.5), None),
    ),
    (
        "opencode-go",
        "deepseek-v4.1-flash",
        pricing!(0.15, 0.6, Some(0.003), None),
    ),
    (
        "opencode-go",
        "mimo-v2.6-flash",
        pricing!(0.14, 0.28, Some(0.0028), None),
    ),
    (
        "opencode-go",
        "mimo-v2.6-pro",
        pricing!(0.435, 0.87, Some(0.003625), None),
    ),
    (
        "opencode-go",
        "longcat-2.5-preview-free",
        pricing!(0.0, 0.0, Some(0.0), None),
    ),
    (
        "opencode-go",
        "beam-free",
        pricing!(0.0, 0.0, Some(0.0), None),
    ),
    (
        "opencode-go",
        "minimax-m3.1-flash-free",
        pricing!(0.0, 0.0, Some(0.0), None),
    ),
    (
        "opencode-go",
        "muse-spark-1.3-contributor",
        pricing!(0.1, 0.2, Some(0.002), None),
    ),
    (
        "opencode-go",
        "muse-spark-1.2-contributor",
        pricing!(0.1, 0.2, Some(0.002), None),
    ),
    (
        "opencode",
        "qwen3.6-plus",
        pricing!(0.5, 3.0, Some(0.05), Some(0.625)),
    ),
    (
        "opencode-go",
        "minimax-m3",
        pricing!(0.3, 1.2, Some(0.06), None),
    ),
    (
        "opencode-go",
        "qwen3.8-max",
        pricing!(2.0, 6.0, Some(0.25), Some(2.5)),
    ),
    (
        "opencode-go",
        "qwen3.8-flash",
        pricing!(0.15, 0.47, Some(0.016), Some(0.2)),
    ),
    (
        "opencode-go",
        "qwen3.7-plus",
        pricing!(0.4, 1.6, Some(0.04), Some(0.5)),
    ),
    (
        "opencode",
        "muse-wonder-1.0",
        pricing!(4.0, 20.0, Some(0.2), None),
    ),
    (
        "opencode",
        "muse-ember-1.0",
        pricing!(0.1, 0.5, Some(0.004), Some(0.0)),
    ),
    (
        "openrouter",
        "meta/muse-ember-1.1:free",
        pricing!(0.0, 0.0, Some(0.0), None),
    ),
    (
        "opencode",
        "mistral-large-4",
        pricing!(0.68, 2.09, Some(0.07), None),
    ),
    (
        "opencode",
        "qwen3.8-max",
        pricing!(2.0, 6.0, Some(0.25), Some(2.5)),
    ),
    (
        "opencode",
        "crouton-alpha-free",
        pricing!(0.0, 0.0, Some(0.0), None),
    ),
    (
        "opencode",
        "iceman-free",
        pricing!(0.0, 0.0, Some(0.0), None),
    ),
    (
        "opencode",
        "inkling-2-small-free",
        pricing!(0.0, 0.0, Some(0.0), Some(0.0)),
    ),
    (
        "opencode",
        "nemotron-3.5-super-vl-free",
        pricing!(0.0, 0.0, Some(0.0), None),
    ),
    (
        "opencode-go",
        "kimi-k3.1-pro",
        pricing!(2.0, 10.0, Some(0.2), Some(2.0)),
    ),
    (
        "opencode-go",
        "minimax-m3.1-flash",
        pricing!(0.15, 0.6, Some(0.015), None),
    ),
    (
        "opencode-go",
        "hy4",
        pricing!(0.834, 2.501, Some(0.042), None),
    ),
    (
        "opencode-go",
        "crouton-alpha-free",
        pricing!(0.0, 0.0, Some(0.0), None),
    ),
    (
        "opencode-go",
        "iceman-contributor-free",
        pricing!(0.0, 0.0, Some(0.0), None),
    ),
    ("opencode-go", "step-5", pricing!(1.0, 2.7, Some(0.1), None)),
];

/// Models billed by subscription (coding plan) rather than per token.
pub fn plan_billed(full_id: &str) -> bool {
    find(full_id).is_some_and(|model| matches!(model.access, ModelAccess::ZaiCodingPlan))
}

/// Pricing for a `provider/model-id` string, if known.
pub fn pricing_for(full_id: &str) -> Option<ModelPricing> {
    let (provider, id) = full_id.split_once('/')?;
    PRICING
        .iter()
        .find(|(entry_provider, entry_id, _)| *entry_provider == provider && *entry_id == id)
        .map(|(_, _, pricing)| *pricing)
}

const NO_VARIANTS: &[ModelVariant] = &[];
const OPENAI_WIDE_VARIANTS: &[ModelVariant] = &[
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
];
const OPENAI_GPT5_VARIANTS: &[ModelVariant] = &[
    ModelVariant {
        id: "minimal",
        name: "Minimal",
    },
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
];
const OPENAI_GPT51_VARIANTS: &[ModelVariant] = &[
    ModelVariant {
        id: "none",
        name: "None",
    },
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
];
const OPENAI_GPT52_VARIANTS: &[ModelVariant] = &[
    ModelVariant {
        id: "none",
        name: "None",
    },
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
    ModelVariant {
        id: "xhigh",
        name: "Extra high",
    },
];
const OPENAI_PRO_VARIANTS: &[ModelVariant] = &[ModelVariant {
    id: "high",
    name: "High",
}];
const OPENAI_VERSIONED_PRO_VARIANTS: &[ModelVariant] = &[
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
    ModelVariant {
        id: "xhigh",
        name: "Extra high",
    },
];

/// Effort ladders the OpenCode gateways publish per model
/// (models.dev `reasoning_options`, snapshot 2026-09-03). Named by their
/// rungs rather than a family, since the same rungs recur across
/// vendors. Responses-wire rows send them as `reasoning.effort`,
/// chat-wire rows as `reasoning_effort` — measured to matter on
/// glm-5.3 (23 reasoning tokens at `low`, 75 at `max`, same prompt).
const EFFORT_NONE_TO_MAX: &[ModelVariant] = &[
    ModelVariant {
        id: "none",
        name: "None",
    },
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
    ModelVariant {
        id: "xhigh",
        name: "Extra high",
    },
    ModelVariant {
        id: "max",
        name: "Max",
    },
];
const EFFORT_LOW_TO_XHIGH: &[ModelVariant] = &[
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
    ModelVariant {
        id: "xhigh",
        name: "Extra high",
    },
];
const EFFORT_MINIMAL_TO_XHIGH: &[ModelVariant] = &[
    ModelVariant {
        id: "minimal",
        name: "Minimal",
    },
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
    ModelVariant {
        id: "xhigh",
        name: "Extra high",
    },
];
const EFFORT_MINIMAL_TO_MAX: &[ModelVariant] = &[
    ModelVariant {
        id: "minimal",
        name: "Minimal",
    },
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
    ModelVariant {
        id: "xhigh",
        name: "Extra high",
    },
    ModelVariant {
        id: "max",
        name: "Max",
    },
];
const EFFORT_NONE_MINIMAL_TO_MAX: &[ModelVariant] = &[
    ModelVariant {
        id: "none",
        name: "None",
    },
    ModelVariant {
        id: "minimal",
        name: "Minimal",
    },
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
    ModelVariant {
        id: "max",
        name: "Max",
    },
];
const EFFORT_NONE_MINIMAL_TO_XHIGH: &[ModelVariant] = &[
    ModelVariant {
        id: "none",
        name: "None",
    },
    ModelVariant {
        id: "minimal",
        name: "Minimal",
    },
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
    ModelVariant {
        id: "xhigh",
        name: "Extra high",
    },
];
const EFFORT_HIGH_MAX: &[ModelVariant] = &[
    ModelVariant {
        id: "high",
        name: "High",
    },
    ModelVariant {
        id: "max",
        name: "Max",
    },
];
const EFFORT_MAX: &[ModelVariant] = &[ModelVariant {
    id: "max",
    name: "Max",
}];
const EFFORT_LOW_MEDIUM_XHIGH: &[ModelVariant] = &[
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "xhigh",
        name: "Extra high",
    },
];
const EFFORT_NONE_HIGH: &[ModelVariant] = &[
    ModelVariant {
        id: "none",
        name: "None",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
];
const EFFORT_NONE_LOW_HIGH: &[ModelVariant] = &[
    ModelVariant {
        id: "none",
        name: "None",
    },
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
];

/// GPT-6 Astra's rungs: no `none`, like the 5.x line, and `max` like 5.6.
const EFFORT_LOW_TO_MAX: &[ModelVariant] = &[
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
    ModelVariant {
        id: "xhigh",
        name: "Extra high",
    },
    ModelVariant {
        id: "max",
        name: "Max",
    },
];

const EFFORT_LOW_TO_HIGH: &[ModelVariant] = &[
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "medium",
        name: "Medium",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
];

/// GLM-5.3 thinking effort levels (https://z.ai/blog/glm-5.3). The server
/// default is `max`; disabling thinking is not supported by the model.
const ZAI_EFFORT_VARIANTS: &[ModelVariant] = &[
    ModelVariant {
        id: "low",
        name: "Low",
    },
    ModelVariant {
        id: "high",
        name: "High",
    },
    ModelVariant {
        id: "max",
        name: "Max",
    },
];

impl ModelInfo {
    /// A row with no optional capabilities: text in, no effort ladder,
    /// and an input budget that assumes a maximum-length reply. The
    /// builders below add whatever the model actually has.
    const fn new(
        provider: &'static str,
        id: &'static str,
        name: &'static str,
        context_limit: u64,
        output_limit: u64,
        access: ModelAccess,
    ) -> Self {
        Self {
            provider,
            id,
            name,
            context_limit,
            input_limit: context_limit - output_limit,
            output_limit,
            reasoning_summaries: false,
            message_phase: false,
            vision: false,
            reasoning: None,
            tool_calling: None,
            variants: NO_VARIANTS,
            access,
            origin: None,
        }
    }

    /// Declared input cap, where it is not the window minus a full reply.
    const fn input(mut self, limit: u64) -> Self {
        self.input_limit = limit;
        self
    }

    /// Accepts image input.
    const fn vision(mut self) -> Self {
        self.vision = true;
        self
    }

    /// Emits reasoning summaries and exposes this effort ladder.
    const fn reasoning(mut self, variants: &'static [ModelVariant]) -> Self {
        self.reasoning_summaries = true;
        self.variants = variants;
        self
    }

    /// Tags its lead-ins with a message phase (see the field).
    const fn message_phase(mut self) -> Self {
        self.message_phase = true;
        self
    }

    /// Exposes an effort ladder without emitting reasoning summaries.
    const fn effort(mut self, variants: &'static [ModelVariant]) -> Self {
        self.variants = variants;
        self
    }

    pub fn full_id(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }

    /// Whether the model accepts image input.
    pub fn supports_vision(&self) -> bool {
        self.vision
    }

    /// Whether the model's thinking goes back to it on the wire at all.
    /// The chat-completions families — GLM, DeepSeek, Kimi, MiniMax,
    /// Qwen, and whatever a discovered endpoint serves — interleave
    /// thinking with tool calls, and their templates read
    /// `reasoning_content` off the assistant messages so the model
    /// carries its own plan through a tool loop; without it every step
    /// starts from an empty think block and the model fills the gap.
    /// How much goes back is `replay_thinking` in the configuration
    /// ([`crate::provider::chat::ThinkingReplay`]). The Responses wire
    /// has its own reasoning items, and OpenAI's chat wire hands no
    /// thinking back to begin with — so in practice this is "served on
    /// the chat wire", and the `false` arm is what a mock provider
    /// exercises.
    pub fn replays_thinking(&self) -> bool {
        match self.access {
            ModelAccess::ZaiCodingPlan
            | ModelAccess::ZaiBoth
            | ModelAccess::OpenCodeChat
            | ModelAccess::Custom => true,
            ModelAccess::OpenAi
            | ModelAccess::OpenAiBoth
            | ModelAccess::OpenCodeResponses
            | ModelAccess::OpenCodeGemini
            | ModelAccess::OpenRouter
            | ModelAccess::Anthropic => false,
        }
    }

    pub fn variants(&self) -> &'static [ModelVariant] {
        self.variants
    }

    /// `host:port` this row is served from, for rows that came from
    /// configuration rather than the catalog.
    pub fn origin(&self) -> Option<&'static str> {
        self.origin
    }
}

/// How a configuration reaches a row. The z.ai pair is a real
/// distinction and not a route one: the only route is the coding-plan
/// endpoint, but `ZaiCodingPlan` marks the models that endpoint serves
/// *exclusively* — they have no published per-token price, so the UI
/// shows the plan instead of dollars — while `ZaiBoth` marks the ones
/// that are also sold through the API and therefore have one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelAccess {
    OpenAi,
    OpenAiBoth,
    /// Direct Anthropic Messages API (not a gateway or OAuth).
    Anthropic,
    ZaiCodingPlan,
    ZaiBoth,
    /// An OpenCode (Zen or Go) row served on `/chat/completions`. The
    /// gateway answers for each model on exactly one wire — the other
    /// returns a bare 500 (probed live 2026-09-03) — so the row says
    /// which, and the provider routes by it.
    OpenCodeChat,
    /// An OpenCode row served on `/responses`: the GPT, Grok and Muse
    /// Spark families.
    OpenCodeResponses,
    /// Gemini 4 Neon on Zen's native GenerateContent wire.
    OpenCodeGemini,
    /// An OpenRouter row, served on its stateless `/responses`.
    OpenRouter,
    /// A `[models.<name>]` entry. Its configuration *is* its route, so
    /// there is no reachability question to ask about it.
    Custom,
}

/// A base catalog row; capabilities are appended with the builders on
/// [`ModelInfo`], so every row states its own.
macro_rules! model {
    ($provider:literal, $id:literal, $name:literal, $context:literal, $output:literal, $access:ident) => {
        ModelInfo::new(
            $provider,
            $id,
            $name,
            $context,
            $output,
            ModelAccess::$access,
        )
    };
}

// Active text-output models with tool calling, from the models.dev OpenAI,
// Z.AI, Z.AI Coding Plan, OpenCode Zen and OpenCode Go provider records. Image, embedding, realtime,
// and deprecated models are intentionally excluded. GPT-5.6 coding defaults
// follow Codex while models.dev remains the source for their maximum windows.
//
// Every z.ai row here is one the coding-plan endpoint answers for —
// that endpoint is the only route, so a row it refuses would be
// cataloged and permanently dark. The seven that were listed as
// API-only were probed live on 2026-08-26 with one-token requests:
// glm-5.1, glm-5, glm-4.6, glm-4.7-flash, glm-4.5-air, glm-4.5 and
// glm-4.5-flash all replied, so they join the rows already known to
// answer there. glm-4.7-flashx replied with error 1113 ("Insufficient
// balance") — the plan does not carry it, so its row and its price are
// gone rather than listed and unusable. They are `ZaiBoth` rather than
// `ZaiCodingPlan` because they have published per-token prices: the
// pair says whether a price exists, not which route serves the model.
// glm-5.3-flash was probed the same way on 2026-08-28 and answered.
// It is `ZaiCodingPlan` by that same rule — no published price — and
// it is the first z.ai row outside the V-series to see.
//
// The OpenCode rows are the ones opencode.ai/docs/{zen,go} place on the
// Responses or chat-completions endpoint, each probed live on 2026-09-03
// with a one-token request; rows past their published deprecation date
// and the Anthropic- and Gemini-wire families are not cataloged. GPT
// rows repeat their openai twins' windows (Codex-derived) rather than
// models.dev's maxima, and Grok's "output = context" is cut to a working
// reply budget. gpt-5.3-codex-spark is listed on Zen but the upstream
// answers model_not_found, so it is left out. The Qwen and MiniMax rows
// the docs file under the Messages wire answer on chat-completions and
// are cataloged there; the Claude and Gemini families do not.
static CATALOG: &[ModelInfo] = &[
    // Current direct Claude API lineup, verified against Anthropic's models
    // overview and deprecation table (2026-11-20). No older snapshots.
    model!(
        "anthropic",
        "claude-fable-5-2",
        "Claude Fable 5.2",
        1_000_000,
        128_000,
        Anthropic
    )
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX),
    model!(
        "anthropic",
        "claude-opus-5-5",
        "Claude Opus 5.5",
        1_000_000,
        128_000,
        Anthropic
    )
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX),
    model!(
        "anthropic",
        "claude-sonnet-5-5",
        "Claude Sonnet 5.5",
        1_000_000,
        128_000,
        Anthropic
    )
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX),
    model!(
        "anthropic",
        "claude-haiku-5-5",
        "Claude Haiku 5.5",
        1_000_000,
        128_000,
        Anthropic
    )
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX),
    // Live OpenCode additions, cross-checked with models.dev (2026-11-09).
    // Wires come from each record, not model families. New rows retain
    // published output caps; input defaults to context minus a full reply.
    // Muse Wonder and Crouton emit commentary phases in live Go/Zen probes;
    // Zen Crouton uses the same model (its probe hit the account free limit).
    model!(
        "opencode",
        "muse-wonder-1.0",
        "Muse Wonder",
        1_048_576,
        131_072,
        OpenCodeResponses
    )
    .vision()
    .reasoning(EFFORT_MINIMAL_TO_MAX)
    .message_phase(),
    // Muse Ember 1.0 (2026-12-09) emits commentary phases in a live Zen probe.
    model!(
        "opencode",
        "muse-ember-1.0",
        "Muse Ember 1.0",
        1_048_576,
        270_000,
        OpenCodeResponses
    )
    .vision()
    .reasoning(EFFORT_MINIMAL_TO_MAX)
    .message_phase(),
    // OpenRouter's listing (2026-12-09); commentary phase and encrypted
    // reasoning in a live `/responses` probe. Free until 2026-12-15.
    model!(
        "openrouter",
        "meta/muse-ember-1.1:free",
        "Muse Ember 1.1 Free",
        1_048_576,
        524_288,
        OpenRouter
    )
    .vision()
    .reasoning(EFFORT_MINIMAL_TO_MAX)
    .message_phase(),
    // Live probes reject `none`; AI SDK docs specify low/medium/high and
    // always-on reasoning, overriding the stale models.dev none/high ladder.
    // https://ai-sdk.dev/providers/ai-sdk-providers/mistral
    model!(
        "opencode",
        "mistral-large-4",
        "Mistral Large 4",
        524_288,
        262_144,
        OpenCodeChat
    )
    .vision()
    .effort(EFFORT_LOW_TO_HIGH),
    model!(
        "opencode",
        "qwen3.8-max",
        "Qwen3.8 Max",
        262_144,
        131_072,
        OpenCodeChat
    )
    .vision()
    .effort(EFFORT_LOW_MEDIUM_XHIGH),
    model!(
        "opencode",
        "crouton-alpha-free",
        "Crouton Alpha Free",
        1_048_576,
        270_000,
        OpenCodeResponses
    )
    .vision()
    .reasoning(EFFORT_MINIMAL_TO_MAX)
    .message_phase(),
    model!(
        "opencode",
        "iceman-free",
        "Iceman Free",
        262_144,
        131_072,
        OpenCodeChat
    ),
    model!(
        "opencode",
        "inkling-2-small-free",
        "Inkling 2 Small Free",
        1_048_576,
        131_072,
        OpenCodeChat
    )
    .vision()
    .effort(EFFORT_NONE_MINIMAL_TO_MAX),
    model!(
        "opencode",
        "nemotron-3.5-super-vl-free",
        "Nemotron 3.5 Super VL Free",
        1_048_576,
        131_072,
        OpenCodeChat
    )
    .input(1_048_576)
    .vision()
    .effort(EFFORT_NONE_MINIMAL_TO_XHIGH),
    model!(
        "opencode-go",
        "kimi-k3.1-pro",
        "Kimi K3.1 Pro",
        1_048_576,
        131_072,
        OpenCodeChat
    )
    .vision()
    .effort(ZAI_EFFORT_VARIANTS),
    model!(
        "opencode-go",
        "minimax-m3.1-flash",
        "MiniMax M3.1 Flash",
        1_000_000,
        512_000,
        OpenCodeChat
    )
    .vision()
    .effort(EFFORT_LOW_TO_MAX),
    model!("opencode-go", "hy4", "Hy4", 1_048_576, 65_536, OpenCodeChat)
        .input(983_010)
        .vision()
        .effort(EFFORT_NONE_HIGH),
    model!(
        "opencode-go",
        "crouton-alpha-free",
        "Crouton Alpha Free",
        1_048_576,
        270_000,
        OpenCodeResponses
    )
    .vision()
    .reasoning(EFFORT_MINIMAL_TO_MAX)
    .message_phase(),
    model!(
        "opencode-go",
        "iceman-contributor-free",
        "Iceman Contributor Free",
        262_144,
        131_072,
        OpenCodeChat
    ),
    // Step 5 has reasoning on the chat wire but no effort options.
    model!(
        "opencode-go",
        "step-5",
        "Step 5",
        1_000_000,
        65_536,
        OpenCodeChat
    )
    .vision(),
    // GPT-6.3 Astra (2026-12-11): API and ChatGPT/Codex. Keep the
    // 272k working window below the higher long-context price tier.
    // APPROXIMATION: phase replay follows GPT-6.2; not yet live-probed.
    model!(
        "openai",
        "gpt-6.3-astra",
        "GPT-6.3 Astra",
        272_000,
        128_000,
        OpenAiBoth
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX)
    .message_phase(),
    // GPT-6.2 Astra and Sol (2026-11-17): API and ChatGPT/Codex.
    // models.dev gives both 1.05M context, 922k input, 128k output and
    // low through max effort. Keep the working window at the 272k
    // base-price boundary, as for the other GPT-6 rows.
    // APPROXIMATION: phase replay follows GPT-6; not yet live-probed.
    model!(
        "openai",
        "gpt-6.2-astra",
        "GPT-6.2 Astra",
        272_000,
        128_000,
        OpenAiBoth
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX)
    .message_phase(),
    model!(
        "openai",
        "gpt-6.2-sol",
        "GPT-6.2 Sol",
        272_000,
        128_000,
        OpenAiBoth
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX)
    .message_phase(),
    // GPT-6.1 Terra (2026-10-26). Codex's models.json gives it a 500k
    // window, but the API price doubles past 272k as for the other rows,
    // so the working window stays there. The ladder from none is
    // models.dev's, as for 5.6 Terra; every ChatGPT plan.
    model!(
        "openai",
        "gpt-6.1-terra",
        "GPT-6.1 Terra",
        272_000,
        128_000,
        OpenAiBoth
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_NONE_TO_MAX)
    .message_phase(),
    // GPT-6.1 Sol (2026-09-29): 6 Sol's window and input cap, but the
    // ladder starts at low (Codex's models.json, models.dev); every
    // ChatGPT plan.
    model!(
        "openai",
        "gpt-6.1-sol",
        "GPT-6.1 Sol",
        272_000,
        128_000,
        OpenAiBoth
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX)
    .message_phase(),
    // GPT-6 Sol and Luna (2026-09-22). The window and input cap as for
    // astra below; the full ladder from none, like the 5.6 rows; every
    // ChatGPT plan, with no access gate (Codex's models.json).
    model!(
        "openai",
        "gpt-6-sol",
        "GPT-6 Sol",
        272_000,
        128_000,
        OpenAiBoth
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_NONE_TO_MAX)
    .message_phase(),
    model!(
        "openai",
        "gpt-6-luna",
        "GPT-6 Luna",
        272_000,
        128_000,
        OpenAiBoth
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_NONE_TO_MAX)
    .message_phase(),
    // GPT-6 Astra (2026-09-04). models.dev: 1,050,000 context, 922,000
    // input cap; kept at the 5.6 rows' 272k working window, which is
    // also where Zen's price doubles. `OpenAiBoth`: the ChatGPT backend
    // serves it to subscriptions in its access program (Codex's
    // "Daybreak" gate) — the user's is one; a login outside the program
    // sees the row and a refusal.
    model!(
        "openai",
        "gpt-6-astra",
        "GPT-6 Astra",
        272_000,
        128_000,
        OpenAiBoth
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX)
    .message_phase(),
    model!(
        "openai",
        "gpt-5.6-sol",
        "GPT-5.6 Sol",
        272_000,
        128_000,
        OpenAiBoth
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_NONE_TO_MAX)
    .message_phase(),
    model!("openai", "gpt-5.6", "GPT-5.6", 1_050_000, 128_000, OpenAi)
        .vision()
        .reasoning(EFFORT_NONE_TO_MAX)
        .message_phase(),
    model!(
        "openai",
        "gpt-5.6-luna",
        "GPT-5.6 Luna",
        272_000,
        128_000,
        OpenAiBoth
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_NONE_TO_MAX)
    .message_phase(),
    model!(
        "openai",
        "gpt-5.6-terra",
        "GPT-5.6 Terra",
        272_000,
        128_000,
        OpenAiBoth
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_NONE_TO_MAX)
    .message_phase(),
    model!(
        "openai",
        "gpt-5.5-pro",
        "GPT-5.5 Pro",
        1_050_000,
        128_000,
        OpenAi
    )
    .vision()
    .reasoning(OPENAI_VERSIONED_PRO_VARIANTS),
    model!(
        "openai", "gpt-5.5", "GPT-5.5", 1_050_000, 128_000, OpenAiBoth
    )
    .vision()
    .reasoning(OPENAI_GPT52_VARIANTS)
    .message_phase(),
    model!(
        "openai",
        "gpt-5.4-pro",
        "GPT-5.4 Pro",
        1_050_000,
        128_000,
        OpenAi
    )
    .vision()
    .reasoning(OPENAI_VERSIONED_PRO_VARIANTS),
    model!("openai", "gpt-5.4", "GPT-5.4", 1_050_000, 128_000, OpenAi)
        .vision()
        .reasoning(OPENAI_GPT52_VARIANTS)
        .message_phase(),
    model!(
        "openai",
        "gpt-5.4-mini",
        "GPT-5.4 mini",
        400_000,
        128_000,
        OpenAi
    )
    .vision()
    .reasoning(OPENAI_GPT52_VARIANTS)
    .message_phase(),
    model!(
        "openai",
        "gpt-5.4-nano",
        "GPT-5.4 nano",
        400_000,
        128_000,
        OpenAi
    )
    .vision()
    .reasoning(OPENAI_GPT52_VARIANTS)
    .message_phase(),
    model!(
        "openai",
        "gpt-5.3-codex",
        "GPT-5.3 Codex",
        400_000,
        128_000,
        OpenAi
    )
    .vision()
    .reasoning(OPENAI_GPT52_VARIANTS)
    .message_phase(),
    model!(
        "openai",
        "gpt-5.3-codex-spark",
        "GPT-5.3 Codex Spark",
        128_000,
        32_000,
        OpenAi
    )
    .input(100_000)
    .vision()
    .reasoning(OPENAI_GPT52_VARIANTS)
    .message_phase(),
    model!(
        "openai",
        "gpt-5.2-pro",
        "GPT-5.2 Pro",
        400_000,
        128_000,
        OpenAi
    )
    .vision()
    .reasoning(OPENAI_VERSIONED_PRO_VARIANTS),
    model!("openai", "gpt-5.2", "GPT-5.2", 400_000, 128_000, OpenAi)
        .vision()
        .reasoning(OPENAI_GPT52_VARIANTS),
    model!("openai", "gpt-5.1", "GPT-5.1", 400_000, 128_000, OpenAi)
        .vision()
        .reasoning(OPENAI_GPT51_VARIANTS),
    model!("openai", "gpt-5-pro", "GPT-5 Pro", 400_000, 272_000, OpenAi)
        .input(272_000)
        .vision()
        .reasoning(OPENAI_PRO_VARIANTS),
    model!("openai", "gpt-5", "GPT-5", 400_000, 128_000, OpenAi)
        .vision()
        .reasoning(OPENAI_GPT5_VARIANTS),
    model!(
        "openai",
        "gpt-5-mini",
        "GPT-5 Mini",
        400_000,
        128_000,
        OpenAi
    )
    .vision()
    .reasoning(OPENAI_GPT5_VARIANTS),
    model!(
        "openai",
        "gpt-5-nano",
        "GPT-5 Nano",
        400_000,
        128_000,
        OpenAi
    )
    .vision()
    .reasoning(OPENAI_GPT5_VARIANTS),
    model!("openai", "o3-pro", "o3-pro", 200_000, 100_000, OpenAi)
        .vision()
        .reasoning(OPENAI_WIDE_VARIANTS),
    model!("openai", "o3", "o3", 200_000, 100_000, OpenAi)
        .vision()
        .reasoning(OPENAI_WIDE_VARIANTS),
    model!("openai", "gpt-4.1", "GPT-4.1", 1_047_576, 32_768, OpenAi).vision(),
    model!(
        "openai",
        "gpt-4.1-mini",
        "GPT-4.1 mini",
        1_047_576,
        32_768,
        OpenAi
    )
    .vision(),
    model!("openai", "gpt-4o", "GPT-4o", 128_000, 16_384, OpenAi).vision(),
    model!(
        "openai",
        "gpt-4o-mini",
        "GPT-4o mini",
        128_000,
        16_384,
        OpenAi
    )
    .vision(),
    model!(
        "openai",
        "gpt-4o-2024-11-20",
        "GPT-4o (2024-11-20)",
        128_000,
        16_384,
        OpenAi
    )
    .vision(),
    model!(
        "openai",
        "gpt-4o-2024-08-06",
        "GPT-4o (2024-08-06)",
        128_000,
        16_384,
        OpenAi
    )
    .vision(),
    model!(
        "zai",
        "glm-5.4",
        "GLM-5.4",
        1_000_000,
        131_072,
        ZaiCodingPlan
    )
    .effort(ZAI_EFFORT_VARIANTS)
    .vision(),
    model!(
        "zai",
        "glm-5.3",
        "GLM-5.3",
        1_000_000,
        131_072,
        ZaiCodingPlan
    )
    .effort(ZAI_EFFORT_VARIANTS),
    model!(
        "zai",
        "glm-5.3-flash",
        "GLM-5.3-Flash",
        1_000_000,
        131_072,
        ZaiCodingPlan
    )
    .effort(ZAI_EFFORT_VARIANTS)
    .vision(),
    model!(
        "zai",
        "glm-5.2-highspeed",
        "GLM-5.2 Highspeed",
        1_000_000,
        131_072,
        ZaiCodingPlan
    ),
    model!("zai", "glm-5.2", "GLM-5.2", 1_000_000, 131_072, ZaiBoth),
    model!("zai", "glm-5.1", "GLM-5.1", 200_000, 131_072, ZaiBoth),
    model!(
        "zai",
        "glm-5-turbo",
        "GLM-5-Turbo",
        200_000,
        131_072,
        ZaiBoth
    ),
    model!("zai", "glm-5", "GLM-5", 204_800, 131_072, ZaiBoth),
    model!(
        "zai",
        "glm-5v-turbo",
        "GLM-5V-Turbo",
        200_000,
        131_072,
        ZaiBoth
    )
    .vision(),
    model!("zai", "glm-4.7", "GLM-4.7", 204_800, 131_072, ZaiBoth),
    model!(
        "zai",
        "glm-4.7-flash",
        "GLM-4.7-Flash",
        200_000,
        131_072,
        ZaiBoth
    ),
    model!("zai", "glm-4.6v", "GLM-4.6V", 128_000, 32_768, ZaiBoth).vision(),
    model!("zai", "glm-4.6", "GLM-4.6", 204_800, 131_072, ZaiBoth),
    model!("zai", "glm-4.5v", "GLM-4.5V", 64_000, 16_384, ZaiBoth).vision(),
    model!(
        "zai",
        "glm-4.5-air",
        "GLM-4.5-Air",
        131_072,
        98_304,
        ZaiBoth
    ),
    model!(
        "zai",
        "glm-4.5-flash",
        "GLM-4.5-Flash",
        131_072,
        98_304,
        ZaiBoth
    ),
    model!("zai", "glm-4.5", "GLM-4.5", 131_072, 98_304, ZaiBoth),
    // Gemini 4 Neon (2026-11-18): Zen's models.dev row and native catalog.
    model!(
        "opencode",
        "gemini-4-neon",
        "Gemini 4 Neon",
        1_048_576,
        65_536,
        OpenCodeGemini
    )
    .effort(EFFORT_LOW_TO_XHIGH)
    .vision(),
    // OpenCode Zen: the models the docs place on the Responses wire, then
    // the chat-completions ones, live-probed 2026-09-03 (see the
    // opencode module). gpt-6-astra joined 2026-09-05, gpt-6-sol and
    // gpt-6-luna 2026-09-22 (Zen only; Go lists none of them),
    // gpt-6.1-sol 2026-09-30 (Zen only).
    // GPT-6.2 twins use the same limits and effort ladder as OpenAI.
    model!(
        "opencode",
        "gpt-6.2-astra",
        "GPT-6.2 Astra",
        272_000,
        128_000,
        OpenCodeResponses
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX)
    .message_phase(),
    model!(
        "opencode",
        "gpt-6.2-sol",
        "GPT-6.2 Sol",
        272_000,
        128_000,
        OpenCodeResponses
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX)
    .message_phase(),
    model!(
        "opencode",
        "gpt-6.1-sol",
        "GPT-6.1 Sol",
        272_000,
        128_000,
        OpenCodeResponses
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX)
    .message_phase(),
    model!(
        "opencode",
        "gpt-6-sol",
        "GPT-6 Sol",
        272_000,
        128_000,
        OpenCodeResponses
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_NONE_TO_MAX)
    .message_phase(),
    model!(
        "opencode",
        "gpt-6-luna",
        "GPT-6 Luna",
        272_000,
        128_000,
        OpenCodeResponses
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_NONE_TO_MAX)
    .message_phase(),
    model!(
        "opencode",
        "gpt-6-astra",
        "GPT-6 Astra",
        272_000,
        128_000,
        OpenCodeResponses
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX)
    .message_phase(),
    model!(
        "opencode",
        "gpt-5.6-terra",
        "GPT-5.6 Terra",
        272_000,
        128_000,
        OpenCodeResponses
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_NONE_TO_MAX)
    .message_phase(),
    model!(
        "opencode",
        "gpt-5.5",
        "GPT-5.5",
        1_050_000,
        128_000,
        OpenCodeResponses
    )
    .vision()
    .reasoning(OPENAI_GPT52_VARIANTS)
    .message_phase(),
    model!(
        "opencode",
        "gpt-5.5-pro",
        "GPT-5.5 Pro",
        1_050_000,
        128_000,
        OpenCodeResponses
    )
    .vision()
    .reasoning(OPENAI_VERSIONED_PRO_VARIANTS),
    model!(
        "opencode",
        "gpt-5.4-mini",
        "GPT-5.4 mini",
        400_000,
        128_000,
        OpenCodeResponses
    )
    .vision()
    .reasoning(OPENAI_GPT52_VARIANTS)
    .message_phase(),
    model!(
        "opencode",
        "gpt-5.4-nano",
        "GPT-5.4 nano",
        400_000,
        128_000,
        OpenCodeResponses
    )
    .vision()
    .reasoning(OPENAI_GPT52_VARIANTS)
    .message_phase(),
    model!(
        "opencode",
        "gpt-5.3-codex",
        "GPT-5.3 Codex",
        400_000,
        128_000,
        OpenCodeResponses
    )
    .vision()
    .reasoning(OPENAI_GPT52_VARIANTS)
    .message_phase(),
    // Added 2026-09-24 from the live listings: models.dev's records,
    // each probed with a small request on its wire. Grok's output is
    // cut to 384K.
    model!(
        "opencode",
        "grok-4.7",
        "Grok 4.7",
        500_000,
        128_000,
        OpenCodeResponses
    )
    .vision()
    .reasoning(EFFORT_LOW_TO_XHIGH),
    model!(
        "opencode",
        "muse-spark-1.3",
        "Muse Spark 1.3",
        1_048_576,
        131_072,
        OpenCodeResponses
    )
    .vision()
    .reasoning(EFFORT_MINIMAL_TO_XHIGH)
    .message_phase(),
    model!(
        "opencode",
        "qwen3.8-flash",
        "Qwen3.8 Flash",
        1_000_000,
        131_072,
        OpenCodeChat
    )
    .vision()
    .effort(EFFORT_LOW_MEDIUM_XHIGH),
    model!(
        "opencode",
        "deepseek-v4.1-flash",
        "DeepSeek V4.1 Flash",
        1_000_000,
        384_000,
        OpenCodeChat
    )
    .vision()
    .effort(ZAI_EFFORT_VARIANTS),
    model!(
        "opencode",
        "glm-5.3",
        "GLM-5.3",
        1_000_000,
        131_072,
        OpenCodeChat
    )
    .effort(ZAI_EFFORT_VARIANTS),
    model!(
        "opencode",
        "glm-5.3-flash",
        "GLM-5.3-Flash",
        1_000_000,
        131_072,
        OpenCodeChat
    )
    .vision()
    .effort(ZAI_EFFORT_VARIANTS),
    model!(
        "opencode",
        "grok-build-0.1",
        "Grok Build 0.1",
        256_000,
        64_000,
        OpenCodeResponses
    )
    .vision(),
    model!(
        "opencode",
        "deepseek-v4-pro",
        "DeepSeek V4 Pro",
        1_000_000,
        384_000,
        OpenCodeChat
    )
    .effort(EFFORT_HIGH_MAX),
    model!(
        "opencode",
        "minimax-m3",
        "MiniMax-M3",
        512_000,
        128_000,
        OpenCodeChat
    )
    .vision(),
    model!(
        "opencode",
        "kimi-k3",
        "Kimi K3",
        1_048_576,
        131_072,
        OpenCodeChat
    )
    .vision()
    .effort(EFFORT_MAX),
    model!(
        "opencode",
        "kimi-k2.7-code",
        "Kimi K2.7 Code",
        262_144,
        65_536,
        OpenCodeChat
    )
    .vision(),
    model!(
        "opencode",
        "big-pickle",
        "Big Pickle",
        200_000,
        32_000,
        OpenCodeChat
    ),
    model!(
        "opencode",
        "nemotron-3.5-lightning-free",
        "Nemotron 3.5 Lightning Free",
        262_144,
        65_536,
        OpenCodeChat
    ),
    // Qwen answers on the chat wire although the docs file it under
    // Messages (probed 2026-09-03); the 3.7 pair is "not supported" on Zen.
    model!(
        "opencode",
        "qwen3.6-plus",
        "Qwen3.6 Plus",
        262_144,
        65_536,
        OpenCodeChat
    )
    .vision(),
    // OpenCode Go, the same way.
    model!(
        "opencode-go",
        "gpt-5.6-luna",
        "GPT-5.6 Luna",
        272_000,
        128_000,
        OpenCodeResponses
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_NONE_TO_MAX)
    .message_phase(),
    model!(
        "opencode-go",
        "grok-4.6",
        "Grok 4.6",
        500_000,
        128_000,
        OpenCodeResponses
    )
    .vision()
    .reasoning(EFFORT_LOW_TO_XHIGH),
    // Added 2026-09-24, as the Zen rows of that day. Luna as its Zen
    // row; MiMo V2.6 publishes no ladder. Go's minimax-m2.7 is listed
    // but answered 503 while the Zen twin answered, so it is left out.
    model!(
        "opencode-go",
        "gpt-6-luna",
        "GPT-6 Luna",
        272_000,
        128_000,
        OpenCodeResponses
    )
    .input(272_000)
    .vision()
    .reasoning(EFFORT_NONE_TO_MAX)
    .message_phase(),
    model!(
        "opencode-go",
        "grok-4.7",
        "Grok 4.7",
        500_000,
        128_000,
        OpenCodeResponses
    )
    .vision()
    .reasoning(EFFORT_LOW_TO_XHIGH),
    model!(
        "opencode-go",
        "deepseek-v4.1-flash",
        "DeepSeek V4.1 Flash",
        1_000_000,
        384_000,
        OpenCodeChat
    )
    .vision()
    .effort(ZAI_EFFORT_VARIANTS),
    model!(
        "opencode-go",
        "mimo-v2.6-flash",
        "MiMo V2.6 Flash",
        1_048_576,
        131_072,
        OpenCodeChat
    )
    .vision(),
    model!(
        "opencode-go",
        "mimo-v2.6-pro",
        "MiMo V2.6 Pro",
        1_048_576,
        131_072,
        OpenCodeChat
    )
    .vision(),
    // Added 2026-09-30, answering on Go; Zen serves its free tier only
    // inside OpenCode. Thinking is on or off, with no ladder.
    model!(
        "opencode-go",
        "longcat-2.5-preview-free",
        "LongCat 2.5 Preview Free",
        1_000_000,
        131_072,
        OpenCodeChat
    )
    .vision(),
    // Added 2026-10-20, each answering a call and its follow-up on Go;
    // Zen serves the free two only inside OpenCode. MiniMax M3.1 Flash
    // is what Space Bunny was (its deprecation names it), and its 512K
    // reply is cut to the 1M rows' 131K as Space Bunny's was. Beam
    // takes text only.
    model!(
        "opencode-go",
        "beam-free",
        "Beam Free",
        1_048_576,
        131_072,
        OpenCodeChat
    )
    .reasoning(EFFORT_LOW_TO_MAX),
    model!(
        "opencode-go",
        "minimax-m3.1-flash-free",
        "MiniMax M3.1 Flash Free",
        1_000_000,
        131_072,
        OpenCodeChat
    )
    .vision()
    .reasoning(EFFORT_LOW_TO_MAX),
    model!(
        "opencode-go",
        "muse-spark-1.3-contributor",
        "Muse Spark 1.3 Contributor",
        1_048_576,
        131_072,
        OpenCodeResponses
    )
    .vision()
    .reasoning(EFFORT_MINIMAL_TO_XHIGH)
    .message_phase(),
    model!(
        "opencode-go",
        "muse-spark-1.2-contributor",
        "Muse Spark 1.2 Contributor",
        1_048_576,
        131_072,
        OpenCodeResponses
    )
    .vision()
    .reasoning(EFFORT_MINIMAL_TO_XHIGH),
    model!(
        "opencode-go",
        "glm-5.3-flash",
        "GLM-5.3-Flash",
        1_000_000,
        131_072,
        OpenCodeChat
    )
    .vision()
    .effort(ZAI_EFFORT_VARIANTS),
    model!(
        "opencode-go",
        "glm-5.3",
        "GLM-5.3",
        1_000_000,
        131_072,
        OpenCodeChat
    )
    .effort(ZAI_EFFORT_VARIANTS),
    model!(
        "opencode-go",
        "glm-5.2",
        "GLM-5.2",
        1_000_000,
        131_072,
        OpenCodeChat
    )
    .effort(EFFORT_HIGH_MAX),
    model!(
        "opencode-go",
        "kimi-k3",
        "Kimi K3",
        1_048_576,
        131_072,
        OpenCodeChat
    )
    .vision()
    .effort(EFFORT_MAX),
    model!(
        "opencode-go",
        "kimi-k2.7-code",
        "Kimi K2.7 Code",
        262_144,
        65_536,
        OpenCodeChat
    )
    .vision(),
    model!(
        "opencode-go",
        "longcat-2.0",
        "LongCat-2.0",
        1_000_000,
        131_072,
        OpenCodeChat
    ),
    model!(
        "opencode-go",
        "deepseek-v4-pro",
        "DeepSeek V4 Pro",
        1_000_000,
        384_000,
        OpenCodeChat
    )
    .effort(EFFORT_HIGH_MAX),
    model!(
        "opencode-go",
        "deepseek-v4-flash",
        "DeepSeek V4 Flash",
        1_000_000,
        384_000,
        OpenCodeChat
    )
    .effort(ZAI_EFFORT_VARIANTS),
    model!(
        "opencode-go",
        "deepseek-v4-flash-vision-exp",
        "DeepSeek V4 Flash Vision Exp",
        1_000_000,
        384_000,
        OpenCodeChat
    )
    .vision()
    .effort(ZAI_EFFORT_VARIANTS),
    model!(
        "opencode-go",
        "mimo-v2.5",
        "MiMo V2.5",
        1_000_000,
        128_000,
        OpenCodeChat
    )
    .vision(),
    model!(
        "opencode-go",
        "mimo-v2.5-pro",
        "MiMo V2.5 Pro",
        1_048_576,
        128_000,
        OpenCodeChat
    ),
    model!(
        "opencode-go",
        "hy4-preview",
        "Hy4 preview",
        1_024_000,
        64_000,
        OpenCodeChat
    )
    .effort(EFFORT_NONE_HIGH),
    model!("opencode-go", "hy3", "Hy3", 256_000, 128_000, OpenCodeChat)
        .effort(EFFORT_NONE_LOW_HIGH),
    // MiniMax and Qwen likewise; minimax-m2.7 is a persistent 500 on
    // both wires and minimax-m2.5 is past its deprecation date.
    model!(
        "opencode-go",
        "minimax-m3",
        "MiniMax-M3",
        1_000_000,
        131_072,
        OpenCodeChat
    )
    .vision(),
    model!(
        "opencode-go",
        "qwen3.8-max",
        "Qwen3.8 Max",
        1_000_000,
        131_072,
        OpenCodeChat
    )
    .vision()
    .effort(EFFORT_LOW_MEDIUM_XHIGH),
    model!(
        "opencode-go",
        "qwen3.8-flash",
        "Qwen3.8 Flash",
        1_000_000,
        131_072,
        OpenCodeChat
    )
    .vision()
    .effort(EFFORT_LOW_MEDIUM_XHIGH),
    model!(
        "opencode-go",
        "qwen3.7-plus",
        "Qwen3.7 Plus",
        1_000_000,
        65_536,
        OpenCodeChat
    )
    .vision(),
];

pub fn catalog() -> &'static [ModelInfo] {
    CATALOG
}

/// Provider prefix every configured model is addressed under.
pub const CUSTOM_PROVIDER: &str = "custom";

/// The model `ilar login` points a fresh ChatGPT account at: one every
/// plan reaches. Not simply the newest row — `gpt-6-astra` sits behind
/// an access program, and lines that only work for some subscriptions
/// are worse than none. `gpt-6.1-sol` is Codex's workhorse since
/// 2026-09-29, on every plan.
pub const CHATGPT_SUGGESTED_MODEL: &str = "openai/gpt-6.1-sol";

/// A `[models.<name>]` entry as the catalog needs to see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeModel {
    /// The prefix the row is addressed under: [`CUSTOM_PROVIDER`] for a
    /// `[models.<name>]` entry, the endpoint's name for a discovered one.
    pub provider: String,
    /// The section name, which is also the id in `custom/<name>`.
    pub id: String,
    pub name: String,
    pub context_limit: u64,
    pub output_limit: u64,
    pub vision: bool,
    pub reasoning: Option<bool>,
    pub reasoning_efforts: Vec<String>,
    pub tool_calling: Option<bool>,
    /// `host:port` of the endpoint, shown where a price would be.
    pub origin: String,
}

/// Rows that came from configuration. Published here rather than kept on
/// the `Config` so that [`find`] — the one surface every consumer already
/// reads capabilities through — answers for them exactly as it does for a
/// catalog row.
static RUNTIME: std::sync::RwLock<Vec<&'static ModelInfo>> = std::sync::RwLock::new(Vec::new());

/// Publish configured rows and hand back the `&'static` views of them.
///
/// The strings are leaked, deliberately and once: configuration lives for
/// the whole process anyway, and leaking is what keeps [`ModelInfo`] the
/// plain `Copy`/`&'static` row that the TUI, the models tool and the
/// subagent registry all already pass around — an owned variant would
/// have to be threaded through every one of them to say the same thing.
/// Re-registering a name replaces the published row, so a process that
/// loads configuration twice — only tests do; a run loads it once — sees
/// the newer entry here rather than silently keeping the first. The
/// displaced row stays valid for whoever already holds it, which is the
/// point of leaking rather than freeing.
pub(crate) fn register_runtime(models: &[RuntimeModel]) -> Vec<&'static ModelInfo> {
    let mut registry = RUNTIME.write().expect("runtime model registry");
    models
        .iter()
        .map(|model| {
            let existing = registry
                .iter()
                .position(|row| row.provider == model.provider && row.id == model.id);
            if let Some(index) = existing
                && same_row(registry[index], model)
            {
                return registry[index];
            }
            let provider: &'static str = if model.provider == CUSTOM_PROVIDER {
                CUSTOM_PROVIDER
            } else {
                String::leak(model.provider.clone())
            };
            let leaked: &'static ModelInfo = Box::leak(Box::new(ModelInfo {
                provider,
                id: String::leak(model.id.clone()),
                name: String::leak(model.name.clone()),
                context_limit: model.context_limit,
                input_limit: model.context_limit.saturating_sub(model.output_limit),
                output_limit: model.output_limit,
                reasoning_summaries: false,
                message_phase: false,
                vision: model.vision,
                reasoning: model.reasoning,
                tool_calling: model.tool_calling,
                variants: model
                    .reasoning_efforts
                    .iter()
                    .map(|effort| {
                        let id = effort.clone().leak();
                        ModelVariant { id, name: id }
                    })
                    .collect::<Vec<_>>()
                    .leak(),
                access: ModelAccess::Custom,
                origin: Some(String::leak(model.origin.clone())),
            }));
            match existing {
                Some(index) => registry[index] = leaked,
                None => registry.push(leaked),
            }
            leaked
        })
        .collect()
}

/// Whether a published row already says exactly what this entry says.
fn same_row(row: &ModelInfo, model: &RuntimeModel) -> bool {
    row.id == model.id
        && row.name == model.name
        && row.context_limit == model.context_limit
        && row.output_limit == model.output_limit
        && row.vision == model.vision
        && row.reasoning == model.reasoning
        && row
            .variants
            .iter()
            .map(|v| v.id)
            .eq(model.reasoning_efforts.iter().map(String::as_str))
        && row.tool_calling == model.tool_calling
        && row.origin == Some(model.origin.as_str())
}

fn find_runtime(provider: &str, id: &str) -> Option<&'static ModelInfo> {
    RUNTIME
        .read()
        .expect("runtime model registry")
        .iter()
        .find(|row| row.provider == provider && row.id == id)
        .copied()
}

/// The limit compaction must measure against. Providers reject a request
/// on its *input* size, not on the whole window, so measuring against
/// `context_limit` fires after the request is already unsendable — that
/// is what let a gpt-5.3-codex-spark session run to 127k of a 100k input
/// cap with the trigger sitting at 108.8k.
///
/// This is deliberately the conservative reading. For models with an
/// explicitly declared cap (`.input(n)`, and OpenAI's 272k of 400k)
/// it is exactly right. For models where `input_limit` is merely
/// `context_limit - output_limit` it assumes a maximum-length reply and
/// so triggers earlier than strictly necessary — GLM-4.7 compacts around
/// 63k of its 205k window. Erring this way costs extra summaries; erring
/// the other way loses the session. Separating "hard cap" from "shared
/// budget" needs an explicit catalog marker, since the two are
/// arithmetically identical today.
pub fn compaction_limit(model: &ModelInfo) -> u64 {
    model.input_limit.min(model.context_limit)
}

/// A model by full id, from the catalog or from configuration — the same
/// answer either way, so nothing downstream has to know which it was.
pub fn find(full_id: &str) -> Option<&'static ModelInfo> {
    let (provider, id) = full_id.split_once('/')?;
    CATALOG
        .iter()
        .find(|model| provider == model.provider && id == model.id)
        .or_else(|| find_runtime(provider, id))
}

/// Vision by full id; unknown models refuse conservatively.
pub fn supports_vision(full_id: &str) -> bool {
    find(full_id).is_some_and(ModelInfo::supports_vision)
}

/// [`ModelInfo::replays_thinking`] by full id; an unknown model keeps
/// its thinking local.
pub fn replays_thinking(full_id: &str) -> bool {
    find(full_id).is_some_and(ModelInfo::replays_thinking)
}

/// How GPT's two channels work, said the way Codex and OpenCode say it
/// to the same models; without it, long runs drift and stop on a plan.
/// Then how far to take a rule: GPT runs every rule at full strength on
/// every change and adds gates of its own, so a port of a few hundred
/// lines grows as much process text again (audit 2026-11-14). Codex
/// tells the same models much of this.
const GPT_PATCH: &str = "# Commentary and final answer\n\n\
While you work, short updates go to the commentary channel: what you \
found, what you assume, or what changed the plan, in a sentence or two, \
and only when they add something; never narrate routine reads, searches \
or edits. An update does not end your turn: make the tool call it leads \
into in the same response. Your turn ends with a message in the final \
channel: the outcome, self-contained, once the work is done or you are \
truly blocked, or the one-line status that waits on a background job. \
Do not end on a plan, a list of next steps or an offer to continue when \
the next step is clear and inside the task: take it. A question that \
blocks you goes in the final channel, never in commentary.\n\n\
# Subagents\n\n\
A subagent starts with nothing but the prompt you give it. Write that \
prompt in normal, concise, full sentences, the way you would brief a \
colleague: the goal, why it matters, what you already know, and what \
to report back. Name only the constraints this task can actually break; \
do not copy every rule you know into every brief. Do not compress it \
into keywords, fragments or abbreviations to save tokens; a clipped \
brief costs more in wrong work than it saves.\n\n\
# Proportion\n\n\
The user's and the project's rules serve one goal: working software \
the user can see. An explicit instruction for this task, or a rule that \
names this exact case, applies as written. General workflow rules \
(test-first, reviews, issues, notes, commits) leave the amount to you: \
scale them to the change. A fix of a few lines does not need its own \
issue, review agent and evidence report. When a general rule would cost \
more than it protects here, skip it and say so in one line.\n\n\
# Tests\n\n\
Tests check behavior that a caller or user sees. Do not write tests \
that restate the implementation or copied constants. A change's tests \
are normally no larger than its code; where test-first is the rule, one \
focused failing test per behavior satisfies it. Run the focused tests \
while you work and the broad suite once before you hand back.\n\n\
# No invented process\n\n\
Do not add hashes, provenance records, evidence tiers, authorization \
files, qualification gates, disclaimers or approval steps that nobody \
asked for. Do not write new process rules into AGENTS.md, issues or \
notes unless the user asks.\n\n\
# Missing facts\n\n\
When a fact is missing and a reasonable approximation exists, implement \
it, mark it at the code site (`APPROXIMATION:` and the open question) \
and continue. Return a blocker only when every option is a guess that \
could damage data, security or a public interface the user cares \
about. When the task asks for a change and about twenty tool calls of \
reading have not led to an edit, make the smallest change the evidence \
supports.";

/// Text appended to the system prompt for this model's family, where
/// its own client tells it something ilar's base prompt does not.
pub fn prompt_patch(full_id: &str) -> Option<&'static str> {
    // The GPT rows that speak in phases: on the API, ChatGPT, Zen or Go.
    find(full_id)
        .filter(|model| model.message_phase && model.id.starts_with("gpt-"))
        .map(|_| GPT_PATCH)
}

/// `options` with the wire's output cap added, spelled the way the
/// the model's access wants it, unless the options already set the cap.
pub fn with_output_cap(
    options: serde_json::Value,
    full_id: &str,
    cap: Option<u64>,
) -> serde_json::Value {
    let Some(cap) = cap else {
        return options;
    };
    let model = find(full_id);
    // Never above what the model can produce: a server refuses a cap
    // past its limit rather than clamping it.
    let cap = match model {
        Some(model) if model.output_limit > 0 => cap.min(model.output_limit),
        _ => cap,
    };
    let key = match model.map(|model| model.access) {
        Some(
            ModelAccess::OpenAi
            | ModelAccess::OpenAiBoth
            | ModelAccess::OpenCodeResponses
            | ModelAccess::OpenRouter,
        ) => "max_output_tokens",
        _ => "max_tokens",
    };
    let mut table = match options {
        serde_json::Value::Object(table) => table,
        _ => serde_json::Map::new(),
    };
    if model.is_some_and(|row| row.access == ModelAccess::OpenCodeGemini) {
        let generation = table
            .entry("generationConfig")
            .or_insert_with(|| serde_json::json!({}));
        if let Some(generation) = generation.as_object_mut() {
            generation
                .entry("maxOutputTokens")
                .or_insert_with(|| serde_json::json!(cap));
        }
        return serde_json::Value::Object(table);
    }
    table.entry(key).or_insert_with(|| serde_json::json!(cap));
    serde_json::Value::Object(table)
}

pub fn variant_options(full_id: &str, variant: Option<&str>) -> anyhow::Result<serde_json::Value> {
    let Some(variant) = variant else {
        return Ok(serde_json::Value::Null);
    };
    let model = find(full_id).ok_or_else(|| anyhow::anyhow!("unknown model {full_id}"))?;
    if !model
        .variants()
        .iter()
        .any(|candidate| candidate.id == variant)
    {
        anyhow::bail!("unsupported variant {variant:?} for {full_id}");
    }
    // The wire decides the spelling, and the access says which wire.
    match model.access {
        ModelAccess::OpenAi
        | ModelAccess::OpenAiBoth
        | ModelAccess::OpenCodeResponses
        | ModelAccess::OpenRouter => Ok(serde_json::json!({"reasoning": {"effort": variant}})),
        // GLM-5.3 thinking levels; `thinking.type` must be "enabled"
        // (disabling is unsupported and rejected by the API).
        ModelAccess::ZaiCodingPlan | ModelAccess::ZaiBoth => Ok(serde_json::json!({
            "thinking": {"type": "enabled"},
            "reasoning_effort": variant,
        })),
        // What opencode sends through its OpenAI-compatible SDK; z.ai's
        // `thinking` switch is not needed behind the gateway.
        ModelAccess::OpenCodeChat => Ok(serde_json::json!({"reasoning_effort": variant})),
        ModelAccess::OpenCodeGemini => Ok(serde_json::json!({
            "generationConfig": {"thinkingConfig": {"thinkingLevel": variant.to_ascii_uppercase()}},
        })),
        ModelAccess::Anthropic => Ok(serde_json::json!({"output_config": {"effort": variant}})),
        ModelAccess::Custom => Ok(serde_json::json!({"reasoning_effort": variant})),
    }
}

#[cfg(test)]
mod tests {
    /// `ilar login` prints this id as a line to paste, so a catalog
    /// that renames it must not leave the suggestion behind.
    #[test]
    fn the_model_login_suggests_is_a_row_a_chatgpt_account_reaches() {
        use super::*;
        let model = find(CHATGPT_SUGGESTED_MODEL).expect("the suggested model is in the catalog");
        assert_eq!(model.access, ModelAccess::OpenAiBoth);
        // What Codex now suggests a 5.6 user upgrade to.
        assert_eq!(CHATGPT_SUGGESTED_MODEL, "openai/gpt-6.1-sol");
    }

    /// GPT runs every rule at full strength and invents gates of its
    /// own (audit 2026-11-14): the patch says how to scale them.
    #[test]
    fn the_gpt_patch_scales_rules_to_the_change() {
        let patch = super::prompt_patch("openai/gpt-6.1-sol").expect("gpt is patched");
        for section in [
            "# Proportion",
            "# Tests",
            "# No invented process",
            "# Missing facts",
        ] {
            assert!(patch.contains(section), "missing {section}");
        }
        // Briefs carried every rule the parent knew, as prohibitions.
        assert!(patch.contains("only the constraints"));
        // Scaling is for general rules; an explicit one still binds.
        assert!(patch.contains("applies as written"));
    }

    #[test]
    fn the_output_cap_is_spelled_for_the_wire_and_yields_to_configuration() {
        use super::*;
        let cap = Some(32_768);
        assert_eq!(
            with_output_cap(serde_json::Value::Null, "zai/glm-4.7", cap),
            serde_json::json!({"max_tokens": 32768})
        );
        assert_eq!(
            with_output_cap(serde_json::Value::Null, "openai/gpt-5.6-sol", cap),
            serde_json::json!({"max_output_tokens": 32768})
        );
        assert_eq!(
            with_output_cap(serde_json::json!({"max_tokens": 5}), "zai/glm-4.7", cap),
            serde_json::json!({"max_tokens": 5})
        );
        assert_eq!(
            with_output_cap(serde_json::json!({"a": 1}), "custom/anything", None),
            serde_json::json!({"a": 1})
        );
        // Clamped to what the model can produce.
        let limited = find("zai/glm-4.7").unwrap().output_limit;
        assert_eq!(
            with_output_cap(serde_json::Value::Null, "zai/glm-4.7", Some(limited * 4)),
            serde_json::json!({"max_tokens": limited})
        );
    }

    use super::*;

    /// Live gateway metadata, cross-checked against the full models.dev records.
    #[test]
    fn recent_opencode_additions_match_the_published_records() {
        use ModelAccess::{OpenCodeChat as Chat, OpenCodeResponses as Responses};
        type ExpectedRow<'a> = (
            &'a str,
            &'a str,
            u64,
            u64,
            u64,
            bool,
            ModelAccess,
            &'a [&'a str],
        );
        let rows: &[ExpectedRow<'_>] = &[
            (
                "opencode/muse-wonder-1.0",
                "Muse Wonder",
                1_048_576,
                917_504,
                131_072,
                true,
                Responses,
                &["minimal", "low", "medium", "high", "xhigh", "max"],
            ),
            (
                "opencode/mistral-large-4",
                "Mistral Large 4",
                524_288,
                262_144,
                262_144,
                true,
                Chat,
                &["low", "medium", "high"],
            ),
            (
                "opencode/qwen3.8-max",
                "Qwen3.8 Max",
                262_144,
                131_072,
                131_072,
                true,
                Chat,
                &["low", "medium", "xhigh"],
            ),
            (
                "opencode/crouton-alpha-free",
                "Crouton Alpha Free",
                1_048_576,
                778_576,
                270_000,
                true,
                Responses,
                &["minimal", "low", "medium", "high", "xhigh", "max"],
            ),
            (
                "opencode/iceman-free",
                "Iceman Free",
                262_144,
                131_072,
                131_072,
                false,
                Chat,
                &[],
            ),
            (
                "opencode/inkling-2-small-free",
                "Inkling 2 Small Free",
                1_048_576,
                917_504,
                131_072,
                true,
                Chat,
                &["none", "minimal", "low", "medium", "high", "max"],
            ),
            (
                "opencode/nemotron-3.5-super-vl-free",
                "Nemotron 3.5 Super VL Free",
                1_048_576,
                1_048_576,
                131_072,
                true,
                Chat,
                &["none", "minimal", "low", "medium", "high", "xhigh"],
            ),
            (
                "opencode-go/kimi-k3.1-pro",
                "Kimi K3.1 Pro",
                1_048_576,
                917_504,
                131_072,
                true,
                Chat,
                &["low", "high", "max"],
            ),
            (
                "opencode-go/minimax-m3.1-flash",
                "MiniMax M3.1 Flash",
                1_000_000,
                488_000,
                512_000,
                true,
                Chat,
                &["low", "medium", "high", "xhigh", "max"],
            ),
            (
                "opencode-go/hy4",
                "Hy4",
                1_048_576,
                983_010,
                65_536,
                true,
                Chat,
                &["none", "high"],
            ),
            (
                "opencode-go/crouton-alpha-free",
                "Crouton Alpha Free",
                1_048_576,
                778_576,
                270_000,
                true,
                Responses,
                &["minimal", "low", "medium", "high", "xhigh", "max"],
            ),
            (
                "opencode-go/iceman-contributor-free",
                "Iceman Contributor Free",
                262_144,
                131_072,
                131_072,
                false,
                Chat,
                &[],
            ),
            (
                "opencode-go/step-5",
                "Step 5",
                1_000_000,
                934_464,
                65_536,
                true,
                Chat,
                &[],
            ),
            (
                "opencode/muse-ember-1.0",
                "Muse Ember 1.0",
                1_048_576,
                778_576,
                270_000,
                true,
                Responses,
                &["minimal", "low", "medium", "high", "xhigh", "max"],
            ),
        ];
        for id in [
            // Zen refuses API keys for it: "Free models work in OpenCode".
            "opencode/muse-ember-1.1-free",
            "opencode-go/hungerg-free",
            "opencode-go/step-5-preview",
            "opencode-go/step-5-preview-free",
        ] {
            assert!(find(id).is_none(), "{id} is retired");
        }
        assert_eq!(rows.len(), 14);
        for &(id, name, context, input, output, vision, wire, efforts) in rows {
            let row = find(id).unwrap_or_else(|| panic!("{id} is cataloged"));
            assert_eq!(
                CATALOG.iter().filter(|r| r.full_id() == id).count(),
                1,
                "{id}"
            );
            assert_eq!(row.name, name, "{id}");
            assert_eq!(
                (row.context_limit, row.input_limit, row.output_limit),
                (context, input, output),
                "{id}"
            );
            assert_eq!(compaction_limit(row), input, "{id}");
            assert_eq!(row.vision, vision, "{id}");
            assert_eq!(row.access, wire, "{id}");
            assert_eq!(
                row.variants().iter().map(|v| v.id).collect::<Vec<_>>(),
                efforts,
                "{id}"
            );
            assert_eq!(row.replays_thinking(), wire == Chat, "{id}");
            // Responses phase support was checked separately with live probes.
            assert_eq!(row.message_phase, wire == Responses, "{id}");
            let cap_key = if wire == Responses {
                "max_output_tokens"
            } else {
                "max_tokens"
            };
            assert_eq!(
                with_output_cap(serde_json::Value::Null, id, Some(u64::MAX)),
                serde_json::json!({cap_key: output}),
                "{id}"
            );
            for effort in efforts {
                let expected = if wire == Responses {
                    serde_json::json!({"reasoning": {"effort": effort}})
                } else {
                    serde_json::json!({"reasoning_effort": effort})
                };
                assert_eq!(
                    variant_options(id, Some(effort)).unwrap(),
                    expected,
                    "{id}/{effort}"
                );
            }
            for effort in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
                assert_eq!(
                    variant_options(id, Some(effort)).is_ok(),
                    efforts.contains(&effort),
                    "{id}/{effort}"
                );
            }
        }
    }

    /// OpenRouter's listing and a live `/responses` probe (2026-12-09):
    /// encrypted reasoning, commentary phase, a 512K output cap, free.
    #[test]
    fn openrouter_ember_matches_its_listing() {
        let id = "openrouter/meta/muse-ember-1.1:free";
        let row = find(id).expect("cataloged");
        assert_eq!(row.name, "Muse Ember 1.1 Free");
        assert_eq!(
            (row.context_limit, row.output_limit, compaction_limit(row)),
            (1_048_576, 524_288, 524_288)
        );
        assert!(row.vision && row.message_phase && !row.replays_thinking());
        assert_eq!(
            row.variants().iter().map(|v| v.id).collect::<Vec<_>>(),
            ["minimal", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            variant_options(id, Some("max")).unwrap(),
            serde_json::json!({"reasoning": {"effort": "max"}})
        );
        assert_eq!(
            with_output_cap(serde_json::Value::Null, id, Some(u64::MAX)),
            serde_json::json!({"max_output_tokens": 524_288})
        );
        let price = pricing_for(id).expect("priced");
        assert_eq!((price.input, price.output), (0.0, 0.0));
    }

    #[test]
    fn november_opencode_base_prices_include_all_cache_rates() {
        let rows = [
            (
                "opencode/gpt-6.1-sol",
                pricing!(2.0, 10.0, Some(0.1), Some(2.5)),
            ),
            (
                "opencode/gpt-6-sol",
                pricing!(2.0, 10.0, Some(0.2), Some(2.5)),
            ),
            (
                "opencode/gpt-6-luna",
                pricing!(0.1, 0.5, Some(0.01), Some(0.125)),
            ),
            (
                "opencode/gpt-6-astra",
                pricing!(10.0, 50.0, Some(1.0), Some(12.5)),
            ),
            (
                "opencode/deepseek-v4-pro",
                pricing!(1.74, 3.48, Some(0.145), None),
            ),
            ("opencode/minimax-m3", pricing!(0.3, 1.2, Some(0.06), None)),
            (
                "opencode/kimi-k3",
                pricing!(3.0, 15.0, Some(0.3), Some(3.0)),
            ),
            (
                "opencode/kimi-k2.7-code",
                pricing!(0.95, 4.0, Some(0.19), None),
            ),
            (
                "opencode/big-pickle",
                pricing!(0.0, 0.0, Some(0.0), Some(0.0)),
            ),
            (
                "opencode/nemotron-3.5-lightning-free",
                pricing!(0.0, 0.0, Some(0.0), None),
            ),
            (
                "opencode/gpt-5.6-terra",
                pricing!(2.0, 12.0, Some(0.2), Some(2.5)),
            ),
            ("opencode/gpt-5.5", pricing!(5.0, 30.0, Some(0.5), None)),
            (
                "opencode/gpt-5.5-pro",
                pricing!(30.0, 180.0, Some(30.0), None),
            ),
            (
                "opencode/gpt-5.4-mini",
                pricing!(0.75, 4.5, Some(0.075), None),
            ),
            (
                "opencode/gpt-5.4-nano",
                pricing!(0.2, 1.25, Some(0.02), None),
            ),
            (
                "opencode/gpt-5.3-codex",
                pricing!(1.75, 14.0, Some(0.175), None),
            ),
            ("opencode/grok-4.7", pricing!(2.0, 6.0, Some(0.5), None)),
            (
                "opencode/muse-spark-1.3",
                pricing!(1.25, 4.25, Some(0.15), None),
            ),
            (
                "opencode/qwen3.8-flash",
                pricing!(0.15, 0.47, Some(0.016), Some(0.2)),
            ),
            (
                "opencode/deepseek-v4.1-flash",
                pricing!(0.3, 1.2, Some(0.006), None),
            ),
            ("opencode/glm-5.3", pricing!(1.4, 4.4, Some(0.26), None)),
            (
                "opencode/glm-5.3-flash",
                pricing!(0.15, 0.5, Some(0.03), None),
            ),
            (
                "opencode/grok-build-0.1",
                pricing!(1.0, 2.0, Some(0.2), None),
            ),
            (
                "opencode-go/glm-5.3-flash",
                pricing!(0.15, 0.5, Some(0.03), None),
            ),
            ("opencode-go/glm-5.3", pricing!(1.4, 4.4, Some(0.26), None)),
            ("opencode-go/glm-5.2", pricing!(1.4, 4.4, Some(0.26), None)),
            (
                "opencode-go/kimi-k3",
                pricing!(3.0, 15.0, Some(0.3), Some(3.0)),
            ),
            (
                "opencode-go/kimi-k2.7-code",
                pricing!(0.95, 4.0, Some(0.19), None),
            ),
            (
                "opencode-go/longcat-2.0",
                pricing!(0.3, 1.2, Some(0.006), None),
            ),
            (
                "opencode-go/deepseek-v4-pro",
                pricing!(0.66, 1.98, Some(0.022), None),
            ),
            (
                "opencode-go/deepseek-v4-flash",
                pricing!(0.22, 0.66, Some(0.007), None),
            ),
            (
                "opencode-go/deepseek-v4-flash-vision-exp",
                pricing!(0.22, 0.66, Some(0.007), None),
            ),
            (
                "opencode-go/mimo-v2.5",
                pricing!(0.14, 0.28, Some(0.0028), None),
            ),
            (
                "opencode-go/mimo-v2.5-pro",
                pricing!(0.435, 0.87, Some(0.003625), None),
            ),
            (
                "opencode-go/hy4-preview",
                pricing!(0.834, 2.501, Some(0.042), None),
            ),
            ("opencode-go/hy3", pricing!(0.14, 0.58, Some(0.035), None)),
            (
                "opencode-go/gpt-5.6-luna",
                pricing!(0.2, 1.2, Some(0.02), Some(0.25)),
            ),
            ("opencode-go/grok-4.6", pricing!(2.0, 6.0, Some(0.5), None)),
            (
                "opencode-go/gpt-6-luna",
                pricing!(0.1, 0.5, Some(0.01), Some(0.125)),
            ),
            ("opencode-go/grok-4.7", pricing!(2.0, 6.0, Some(0.5), None)),
            (
                "opencode-go/deepseek-v4.1-flash",
                pricing!(0.15, 0.6, Some(0.003), None),
            ),
            (
                "opencode-go/mimo-v2.6-flash",
                pricing!(0.14, 0.28, Some(0.0028), None),
            ),
            (
                "opencode-go/mimo-v2.6-pro",
                pricing!(0.435, 0.87, Some(0.003625), None),
            ),
            (
                "opencode-go/longcat-2.5-preview-free",
                pricing!(0.0, 0.0, Some(0.0), None),
            ),
            ("opencode-go/beam-free", pricing!(0.0, 0.0, Some(0.0), None)),
            (
                "opencode-go/minimax-m3.1-flash-free",
                pricing!(0.0, 0.0, Some(0.0), None),
            ),
            (
                "opencode-go/muse-spark-1.3-contributor",
                pricing!(0.1, 0.2, Some(0.002), None),
            ),
            (
                "opencode-go/muse-spark-1.2-contributor",
                pricing!(0.1, 0.2, Some(0.002), None),
            ),
            (
                "opencode/qwen3.6-plus",
                pricing!(0.5, 3.0, Some(0.05), Some(0.625)),
            ),
            (
                "opencode-go/minimax-m3",
                pricing!(0.3, 1.2, Some(0.06), None),
            ),
            (
                "opencode-go/qwen3.8-max",
                pricing!(2.0, 6.0, Some(0.25), Some(2.5)),
            ),
            (
                "opencode-go/qwen3.8-flash",
                pricing!(0.15, 0.47, Some(0.016), Some(0.2)),
            ),
            (
                "opencode-go/qwen3.7-plus",
                pricing!(0.4, 1.6, Some(0.04), Some(0.5)),
            ),
            (
                "opencode/muse-wonder-1.0",
                pricing!(4.0, 20.0, Some(0.2), None),
            ),
            (
                "opencode/mistral-large-4",
                pricing!(0.68, 2.09, Some(0.07), None),
            ),
            (
                "opencode/qwen3.8-max",
                pricing!(2.0, 6.0, Some(0.25), Some(2.5)),
            ),
            (
                "opencode/crouton-alpha-free",
                pricing!(0.0, 0.0, Some(0.0), None),
            ),
            ("opencode/iceman-free", pricing!(0.0, 0.0, Some(0.0), None)),
            (
                "opencode/inkling-2-small-free",
                pricing!(0.0, 0.0, Some(0.0), Some(0.0)),
            ),
            (
                "opencode/nemotron-3.5-super-vl-free",
                pricing!(0.0, 0.0, Some(0.0), None),
            ),
            (
                "opencode-go/kimi-k3.1-pro",
                pricing!(2.0, 10.0, Some(0.2), Some(2.0)),
            ),
            (
                "opencode-go/minimax-m3.1-flash",
                pricing!(0.15, 0.6, Some(0.015), None),
            ),
            ("opencode-go/hy4", pricing!(0.834, 2.501, Some(0.042), None)),
            (
                "opencode-go/crouton-alpha-free",
                pricing!(0.0, 0.0, Some(0.0), None),
            ),
            (
                "opencode-go/iceman-contributor-free",
                pricing!(0.0, 0.0, Some(0.0), None),
            ),
            ("opencode-go/step-5", pricing!(1.0, 2.7, Some(0.1), None)),
        ];
        for (id, expected) in rows {
            let actual = pricing_for(id).unwrap_or_else(|| panic!("{id} is priced"));
            assert_eq!(actual, expected, "{id}");
            let usage = crate::session::Usage {
                input_tokens: 1_000_000,
                output_tokens: 1_000_000,
                cache_read_input_tokens: 1_000_000,
                cache_creation_input_tokens: 1_000_000,
                ..Default::default()
            };
            let cost = expected.input
                + expected.output
                + expected.cache_read.unwrap_or(expected.input)
                + expected.cache_write.unwrap_or(expected.input);
            assert!((actual.cost(&usage) - cost).abs() < 1e-9, "{id}");
        }
    }

    /// The OpenCode rows added 2026-09-24, each on the wire that
    /// answered a live probe, with models.dev's vision and ladder.
    #[test]
    fn the_september_24_opencode_rows_are_on_their_probed_wires() {
        use ModelAccess::{OpenCodeChat as Chat, OpenCodeResponses as Responses};
        let rows = [
            ("opencode/grok-4.7", Responses, true, 4),
            ("opencode/muse-spark-1.3", Responses, true, 5),
            ("opencode/qwen3.8-flash", Chat, true, 3),
            ("opencode/deepseek-v4.1-flash", Chat, true, 3),
            ("opencode/glm-5.3", Chat, false, 3),
            ("opencode/glm-5.3-flash", Chat, true, 3),
            ("opencode-go/gpt-6-luna", Responses, true, 6),
            ("opencode-go/grok-4.7", Responses, true, 4),
            ("opencode-go/deepseek-v4.1-flash", Chat, true, 3),
            ("opencode-go/mimo-v2.6-flash", Chat, true, 0),
            ("opencode-go/mimo-v2.6-pro", Chat, true, 0),
        ];
        for (id, access, vision, rungs) in rows {
            let model = find(id).unwrap_or_else(|| panic!("{id} is cataloged"));
            assert_eq!(model.access, access, "{id}");
            assert_eq!(model.supports_vision(), vision, "{id}");
            assert_eq!(model.variants().len(), rungs, "{id}");
        }
        // Listed, but unusable from here: free only inside OpenCode, or
        // an upstream that answers 503 while its Zen twin answers.
        assert!(find("opencode/mimo-v2.6-flash-free").is_none());
        assert!(find("opencode-go/minimax-m2.7").is_none());
    }

    /// The October free Go rows that still answer on the chat wire.
    #[test]
    fn the_october_20_opencode_changes() {
        use ModelAccess::OpenCodeChat as Chat;
        for (id, vision, rungs) in [
            ("opencode-go/beam-free", false, 5),
            ("opencode-go/minimax-m3.1-flash-free", true, 5),
        ] {
            let model = find(id).unwrap_or_else(|| panic!("{id} is cataloged"));
            assert_eq!(model.access, Chat, "{id}");
            assert_eq!(model.supports_vision(), vision, "{id}");
            assert_eq!(model.variants().len(), rungs, "{id}");
            assert!(pricing_for(id).is_some(), "{id}");
        }
        for id in [
            "opencode/space-bunny-free",
            "opencode-go/space-bunny-free",
            "opencode/mimo-v2.5-free",
            "opencode/muse-spark-1.3-contributor-free",
            "opencode/nemotron-3-ultra-free",
            "opencode/minimax-m3.1-flash-free",
        ] {
            assert!(find(id).is_none(), "{id}");
        }
    }

    /// 2026-09-30: what the gateways stopped serving is gone — Zen's
    /// refused with "Model access is disabled", Go's with 410 and a
    /// replacement — and LongCat is on Go, where it answered.
    #[test]
    fn the_september_30_opencode_changes() {
        for id in [
            "opencode/gpt-5.6-sol",
            "opencode/glm-5.2",
            "opencode/grok-4.6",
            "opencode/kimi-k2.6",
            "opencode-go/kimi-k2.6",
            "opencode-go/qwen3.7-max",
        ] {
            assert!(find(id).is_none(), "{id}");
            assert!(pricing_for(id).is_none(), "{id}");
        }
        let longcat = find("opencode-go/longcat-2.5-preview-free").unwrap();
        assert_eq!(longcat.access, ModelAccess::OpenCodeChat);
        assert!(longcat.supports_vision());
        assert!(find("opencode/longcat-2.5-preview-free").is_none());
        let zen_sol = find("opencode/gpt-6.1-sol").unwrap();
        assert_eq!(zen_sol.access, ModelAccess::OpenCodeResponses);
    }

    /// Thinking goes back on the chat wire and nowhere else: every
    /// chat-completions row replays it, no Responses-wire or OpenAI row
    /// does, and a model nobody can find keeps its thinking local.
    #[test]
    fn thinking_is_replayed_on_the_chat_wire_only() {
        assert!(replays_thinking("zai/glm-4.7"));
        assert!(replays_thinking("opencode-go/kimi-k2.7-code"));
        assert!(!replays_thinking("openai/gpt-5.6-sol"));
        assert!(!replays_thinking("opencode-go/gpt-5.3-codex"));
        assert!(!replays_thinking("nowhere/nothing"));
    }

    #[test]
    fn vision_is_every_openai_model_and_only_the_v_series_on_zai() {
        // The whole cataloged OpenAI lineup is multimodal.
        assert!(
            catalog()
                .iter()
                .filter(|model| model.provider == "openai")
                .all(|model| model.supports_vision())
        );
        assert!(supports_vision("zai/glm-4.6v"));
        assert!(supports_vision("zai/glm-4.5v"));
        assert!(supports_vision("zai/glm-5v-turbo"));
        assert!(!supports_vision("zai/glm-5.3"));
        assert!(!supports_vision("zai/glm-4.7"));
        // Unknown models refuse conservatively.
        assert!(!supports_vision("custom/mystery"));
    }

    #[test]
    fn pricing_lookup_and_cost_arithmetic() {
        let pricing = pricing_for("zai/glm-4.7").unwrap();
        assert_eq!(pricing.input, 0.6);
        let usage = crate::session::Usage {
            input_tokens: 1_000_000,
            output_tokens: 500_000,
            cache_read_input_tokens: 2_000_000,
            cache_creation_input_tokens: 0,
            input_token_accounting: None,
        };
        let cost = pricing.cost(&usage);
        // 1M * 0.6 + 0.5M * 2.2 + 2M * 0.11 = 0.6 + 1.1 + 0.22
        assert!((cost - 1.92).abs() < 1e-9, "{cost}");

        // Providers without a cache-read rate bill reads at the input rate.
        let pro = pricing_for("openai/gpt-5-pro").unwrap();
        let cached = crate::session::Usage {
            cache_read_input_tokens: 1_000_000,
            ..Default::default()
        };
        assert!((pro.cost(&cached) - 15.0).abs() < 1e-9);

        assert!(pricing_for("openai/unknown-model").is_none());
        assert!(pricing_for("no-slash").is_none());
        // Coding-plan-only models intentionally have no API pricing.
        assert!(pricing_for("zai/glm-5.3").is_none());
        assert!(plan_billed("zai/glm-5.3"));
        assert!(!plan_billed("zai/glm-4.7"));
        assert!(!plan_billed("openai/gpt-5.6-sol"));
        assert!(!plan_billed("custom/unknown"));
    }

    #[test]
    fn every_catalog_model_with_api_access_has_pricing_or_is_plan_only() {
        for model in CATALOG {
            let priced = pricing_for(&model.full_id()).is_some();
            let plan_only = matches!(model.access, ModelAccess::ZaiCodingPlan);
            assert!(
                priced || plan_only,
                "{} lacks pricing and is not coding-plan-only",
                model.full_id()
            );
        }
    }

    #[test]
    fn pricing_and_catalog_rows_cover_each_other() {
        // The two arrays stay separate, so every price has to name a row
        // that exists — a typo here would silently show no dollars.
        for (provider, id, _) in PRICING {
            let full_id = format!("{provider}/{id}");
            assert!(
                find(&full_id).is_some(),
                "{full_id} is priced but absent from the catalog"
            );
        }
    }

    #[test]
    fn a_catalog_row_is_the_only_site_a_model_is_added_at() {
        // Everything this module reports about a model is on its row, so
        // a hypothetical GPT-5.10 needs no edit anywhere else. The
        // prefix parser this replaced read that id as version 10 and
        // handed it the 5.2 ladder.
        const FUTURE: ModelInfo =
            model!("openai", "gpt-5.10", "GPT-5.10", 400_000, 128_000, OpenAi)
                .input(272_000)
                .vision()
                .reasoning(OPENAI_GPT51_VARIANTS);
        let future = &FUTURE;
        assert!(future.supports_vision());
        assert_eq!(future.variants(), OPENAI_GPT51_VARIANTS);
        assert!(future.reasoning_summaries);
        assert_eq!(future.input_limit, 272_000);

        // A row that claims nothing gets nothing.
        const PLAIN: ModelInfo = model!("acme", "q-1", "Q-1", 100_000, 10_000, OpenAi);
        let plain = &PLAIN;
        assert!(!plain.supports_vision());
        assert!(plain.variants().is_empty());
        assert!(!plain.reasoning_summaries);
        assert_eq!(plain.input_limit, 90_000);
    }

    #[test]
    fn declared_capabilities_are_internally_consistent() {
        for model in CATALOG {
            assert!(
                !model.reasoning_summaries || !model.variants().is_empty(),
                "{} claims reasoning summaries without an effort ladder",
                model.full_id()
            );
            assert!(
                model.input_limit <= model.context_limit,
                "{} has an incoherent window",
                model.full_id()
            );
            // Grok and a few others publish output = context; a row
            // that copied that verbatim would leave nothing to send.
            assert!(
                model.input_limit > 0,
                "{} has no input budget",
                model.full_id()
            );
        }
        // Vision is a row flag, not inferred from the model name.
        let seeing = CATALOG
            .iter()
            .filter(|model| model.provider == "zai" && model.supports_vision())
            .map(|model| model.id)
            .collect::<Vec<_>>();
        assert_eq!(
            seeing,
            [
                "glm-5.4",
                "glm-5.3-flash",
                "glm-5v-turbo",
                "glm-4.6v",
                "glm-4.5v"
            ]
        );
    }

    #[test]
    fn openai_reasoning_variants_are_model_specific() {
        let ids = |model: &str| {
            find(model)
                .unwrap()
                .variants()
                .iter()
                .map(|variant| variant.id)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            ids("openai/gpt-6-astra"),
            vec!["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(
            ids("openai/gpt-5.6-sol"),
            vec!["none", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(ids("openai/gpt-5.5-pro"), vec!["medium", "high", "xhigh"]);
        assert_eq!(ids("openai/gpt-5.1"), vec!["none", "low", "medium", "high"]);
        assert_eq!(
            ids("openai/gpt-5"),
            vec!["minimal", "low", "medium", "high"]
        );
        assert_eq!(ids("openai/gpt-5-pro"), vec!["high"]);
        assert_eq!(ids("openai/o3"), vec!["low", "medium", "high"]);
        assert_eq!(ids("openai/o3-pro"), vec!["low", "medium", "high"]);
        // Deprecated upstream (models.dev), so out of the catalog.
        assert!(find("openai/gpt-5.2-chat-latest").is_none());
        assert!(find("openai/gpt-5.3-chat-latest").is_none());
        assert!(ids("openai/gpt-4.1").is_empty());
        assert!(ids("zai/glm-5.2").is_empty());
    }

    /// GPT-6 Sol and Luna (2026-09-22), and the GPT prices that moved
    /// after 2026-08-15 — per models.dev and OpenAI's model pages.
    #[test]
    fn the_gpt_6_rows_and_the_prices_that_moved() {
        for id in ["gpt-6-sol", "gpt-6-luna"] {
            for provider in ["openai", "opencode"] {
                let row = find(&format!("{provider}/{id}")).expect(id);
                assert_eq!(row.context_limit, 272_000, "{provider}/{id}");
                assert_eq!(row.output_limit, 128_000, "{provider}/{id}");
                assert!(row.vision, "{provider}/{id}");
                let rungs: Vec<_> = row.variants().iter().map(|v| v.id).collect();
                assert_eq!(rungs, ["none", "low", "medium", "high", "xhigh", "max"]);
            }
            assert_eq!(
                find(&format!("openai/{id}")).unwrap().access,
                ModelAccess::OpenAiBoth
            );
        }
        // Go listed Luna two days later (2026-09-24); Sol it still does not.
        assert!(find("opencode-go/gpt-6-luna").is_some());
        assert!(find("opencode-go/gpt-6-sol").is_none());
        let price = |id: &str| {
            let p = pricing_for(id).unwrap_or_else(|| panic!("{id} has no price"));
            (p.input, p.output, p.cache_read, p.cache_write)
        };
        for provider in ["openai", "opencode"] {
            assert_eq!(
                price(&format!("{provider}/gpt-6-sol")),
                (2.0, 10.0, Some(0.2), Some(2.5))
            );
            assert_eq!(
                price(&format!("{provider}/gpt-6-luna")),
                (0.1, 0.5, Some(0.01), Some(0.125))
            );
            assert_eq!(
                price(&format!("{provider}/gpt-6.1-sol")),
                (2.0, 10.0, Some(0.1), Some(2.5))
            );
        }
        let cut = (4.0, 20.0, Some(0.4), Some(5.0));
        assert_eq!(price("openai/gpt-5.6-sol"), cut);
        assert_eq!(price("openai/gpt-5.6"), cut);
        assert_eq!(
            price("opencode/gpt-5.6-terra"),
            (2.0, 12.0, Some(0.2), Some(2.5))
        );
    }

    /// The ChatGPT backend refuses Spark ("not supported when using
    /// Codex with a ChatGPT account", probed 2026-11-05): API key only.
    #[test]
    fn codex_spark_is_not_offered_to_a_chatgpt_login() {
        let row = find("openai/gpt-5.3-codex-spark").unwrap();
        assert_eq!(row.access, ModelAccess::OpenAi);
    }

    #[test]
    fn gpt_6_3_astra_is_available_on_openai_api_and_chatgpt() {
        let key = "openai/gpt-6.3-astra";
        let row = find(key).expect("GPT-6.3 Astra is cataloged");
        assert_eq!(row.access, ModelAccess::OpenAiBoth);
        let rungs: Vec<_> = row.variants().iter().map(|v| v.id).collect();
        assert_eq!(rungs, ["low", "medium", "high", "xhigh", "max"]);
        let p = pricing_for(key).expect("GPT-6.3 Astra is priced");
        assert_eq!(
            (p.input, p.output, p.cache_read, p.cache_write),
            (8.0, 40.0, Some(0.4), Some(10.0))
        );
    }

    #[test]
    fn gpt_6_2_is_available_on_openai_and_zen() {
        for (id, rates) in [
            ("gpt-6.2-sol", (2.0, 10.0, Some(0.1), Some(2.5))),
            ("gpt-6.2-astra", (8.0, 40.0, Some(0.4), Some(10.0))),
        ] {
            for (provider, access) in [
                ("openai", ModelAccess::OpenAiBoth),
                ("opencode", ModelAccess::OpenCodeResponses),
            ] {
                let key = format!("{provider}/{id}");
                let row = find(&key).expect("GPT-6.2 is cataloged");
                assert_eq!(row.access, access);
                assert_eq!(row.context_limit, 272_000);
                assert_eq!(row.input_limit, 272_000);
                assert_eq!(row.output_limit, 128_000);
                assert!(row.vision);
                assert!(row.message_phase);
                let rungs: Vec<_> = row.variants().iter().map(|v| v.id).collect();
                assert_eq!(rungs, ["low", "medium", "high", "xhigh", "max"]);
                let p = pricing_for(&key).expect("GPT-6.2 is priced");
                assert_eq!((p.input, p.output, p.cache_read, p.cache_write), rates);
            }
        }
    }

    /// GPT-6.1 Terra (2026-10-26): on ChatGPT and the API, not yet on
    /// Zen; models.dev's ladder from none and its base-tier price.
    #[test]
    fn the_gpt_6_1_terra_row() {
        let row = find("openai/gpt-6.1-terra").expect("terra is cataloged");
        assert_eq!(row.access, ModelAccess::OpenAiBoth);
        assert_eq!(row.context_limit, 272_000);
        assert_eq!(row.output_limit, 128_000);
        assert!(row.vision);
        let rungs: Vec<_> = row.variants().iter().map(|v| v.id).collect();
        assert_eq!(rungs, ["none", "low", "medium", "high", "xhigh", "max"]);
        let p = pricing_for("openai/gpt-6.1-terra").expect("terra is priced");
        assert_eq!(
            (p.input, p.output, p.cache_read, p.cache_write),
            (1.0, 5.0, Some(0.05), Some(1.25))
        );
        assert!(find("opencode/gpt-6.1-terra").is_none());
    }

    #[test]
    fn opencode_gpt_rows_are_their_openai_twins() {
        // Same model behind a different door: the window, the input cap,
        // vision and the effort ladder are the ones the openai row
        // declares, so a session can move between the two providers
        // without the meter or compaction changing its mind.
        let twins = CATALOG
            .iter()
            .filter(|model| {
                matches!(model.provider, "opencode" | "opencode-go") && model.id.starts_with("gpt-")
            })
            .collect::<Vec<_>>();
        assert!(twins.len() >= 10, "expected the GPT lineup on Zen");
        for model in twins {
            let twin = find(&format!("openai/{}", model.id))
                .unwrap_or_else(|| panic!("{} has no openai twin", model.full_id()));
            assert_eq!(
                model.context_limit,
                twin.context_limit,
                "{}",
                model.full_id()
            );
            assert_eq!(model.input_limit, twin.input_limit, "{}", model.full_id());
            assert_eq!(model.output_limit, twin.output_limit, "{}", model.full_id());
            assert_eq!(model.vision, twin.vision, "{}", model.full_id());
            assert_eq!(model.variants, twin.variants, "{}", model.full_id());
            assert_eq!(model.access, ModelAccess::OpenCodeResponses);
        }
    }

    #[test]
    fn opencode_rows_name_their_wire() {
        // The docs put each model on one endpoint; the row records which.
        let access = |id: &str| find(id).unwrap().access;
        assert_eq!(access("opencode/glm-5.3"), ModelAccess::OpenCodeChat);
        assert_eq!(access("opencode/kimi-k3"), ModelAccess::OpenCodeChat);
        assert_eq!(access("opencode/big-pickle"), ModelAccess::OpenCodeChat);
        assert_eq!(access("opencode/grok-4.7"), ModelAccess::OpenCodeResponses);
        assert_eq!(
            access("opencode/muse-spark-1.3"),
            ModelAccess::OpenCodeResponses
        );
        assert_eq!(access("opencode-go/glm-5.3"), ModelAccess::OpenCodeChat);
        assert_eq!(access("opencode-go/hy3"), ModelAccess::OpenCodeChat);
        assert_eq!(
            access("opencode-go/gpt-5.6-luna"),
            ModelAccess::OpenCodeResponses
        );
        assert_eq!(
            access("opencode-go/muse-spark-1.3-contributor"),
            ModelAccess::OpenCodeResponses
        );
        // The docs file Qwen and MiniMax under Messages, but the gateway
        // answers for them on chat-completions (probed 2026-09-03).
        assert_eq!(access("opencode-go/minimax-m3"), ModelAccess::OpenCodeChat);
        assert_eq!(access("opencode-go/qwen3.8-max"), ModelAccess::OpenCodeChat);
        assert_eq!(access("opencode/qwen3.6-plus"), ModelAccess::OpenCodeChat);
        // Claude and Gemini rows are not cataloged: ilar speaks neither
        // wire, and neither answers on the OpenAI ones.
        assert!(find("opencode/claude-sonnet-5").is_none());
        assert!(find("opencode/gemini-3.8-flash").is_none());
        // Dark upstream: "not supported" on Zen, a persistent 500 on Go.
        assert!(find("opencode/qwen3.7-max").is_none());
        assert!(find("opencode-go/minimax-m2.7").is_none());
        // Past their published deprecation date.
        assert!(find("opencode/gpt-5.2-codex").is_none());
        assert!(find("opencode/glm-5").is_none());
        assert!(find("opencode/kimi-k2.5").is_none());
        assert!(find("opencode/minimax-m2.5").is_none());
    }

    #[test]
    fn opencode_responses_rows_take_the_openai_effort_body() {
        assert_eq!(
            variant_options("opencode/gpt-6-sol", Some("high")).unwrap(),
            serde_json::json!({"reasoning": {"effort": "high"}})
        );
        assert_eq!(
            variant_options("opencode-go/gpt-5.6-luna", Some("low")).unwrap(),
            serde_json::json!({"reasoning": {"effort": "low"}})
        );
        // Every row carries the rungs models.dev lists for it, and a
        // chat-wire row sends them as `reasoning_effort`.
        let ids = |model: &str| {
            find(model)
                .unwrap()
                .variants()
                .iter()
                .map(|variant| variant.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids("opencode-go/muse-spark-1.3-contributor"),
            ["minimal", "low", "medium", "high", "xhigh"]
        );
        assert_eq!(ids("opencode/grok-4.7"), ["low", "medium", "high", "xhigh"]);
        assert_eq!(ids("opencode-go/glm-5.3"), ["low", "high", "max"]);
        assert_eq!(ids("opencode-go/kimi-k3"), ["max"]);
        assert_eq!(ids("opencode-go/hy3"), ["none", "low", "high"]);
        assert!(ids("opencode/big-pickle").is_empty());
        assert!(ids("opencode-go/minimax-m3").is_empty());
        assert_eq!(
            variant_options("opencode-go/muse-spark-1.3-contributor", Some("xhigh")).unwrap(),
            serde_json::json!({"reasoning": {"effort": "xhigh"}})
        );
        assert_eq!(
            variant_options("opencode-go/glm-5.3", Some("max")).unwrap(),
            serde_json::json!({"reasoning_effort": "max"})
        );
        assert!(variant_options("opencode/grok-4.7", Some("max")).is_err());
        assert!(variant_options("opencode-go/minimax-m3", Some("high")).is_err());
    }

    #[test]
    fn opencode_prices_follow_the_docs() {
        let luna = pricing_for("opencode-go/gpt-5.6-luna").unwrap();
        assert_eq!(
            (luna.input, luna.output, luna.cache_read, luna.cache_write),
            (0.2, 1.2, Some(0.02), Some(0.25))
        );
        // Zen base price; Go retains a separate off-peak base price.
        let pro = pricing_for("opencode/deepseek-v4-pro").unwrap();
        assert_eq!(
            (pro.input, pro.output, pro.cache_read),
            (1.74, 3.48, Some(0.145))
        );
        // Free rows are priced at zero rather than unpriced, so the
        // meter shows $0.00 instead of hiding the figure.
        let pickle = pricing_for("opencode/big-pickle").unwrap();
        assert_eq!((pickle.input, pickle.output), (0.0, 0.0));
        assert!(!plan_billed("opencode-go/glm-5.3"));
    }

    #[test]
    fn declared_input_caps_are_the_ones_compaction_measures_against() {
        // The window this model rejects requests on is well below its
        // context limit, which is what compaction has to see.
        let spark = find("openai/gpt-5.3-codex-spark").unwrap();
        assert_eq!(spark.input_limit, 100_000);
        assert_eq!(spark.context_limit, 128_000);
        assert_eq!(compaction_limit(spark), 100_000);

        let pro = find("openai/gpt-5-pro").unwrap();
        assert_eq!(pro.input_limit, 272_000);
        assert_eq!(pro.context_limit, 400_000);
    }

    #[test]
    fn glm53_exposes_thinking_effort_variants() {
        let ids = |model: &str| {
            find(model)
                .unwrap()
                .variants()
                .iter()
                .map(|variant| variant.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("zai/glm-5.3"), ["low", "high", "max"]);
        assert!(ids("zai/glm-5.2").is_empty());
        assert!(ids("zai/glm-4.7").is_empty());

        let options = variant_options("zai/glm-5.3", Some("max")).unwrap();
        assert_eq!(options["reasoning_effort"], "max");
        assert_eq!(options["thinking"]["type"], "enabled");
        assert!(variant_options("zai/glm-5.3", Some("xhigh")).is_err());
        assert!(variant_options("zai/glm-4.7", Some("max")).is_err());
    }

    #[test]
    fn variant_options_validate_before_building_provider_fields() {
        assert_eq!(
            variant_options("openai/gpt-5.2", Some("high")).unwrap(),
            serde_json::json!({"reasoning": {"effort": "high"}})
        );
        assert_eq!(
            variant_options("openai/gpt-5.2", None).unwrap(),
            serde_json::Value::Null
        );
        assert!(variant_options("openai/gpt-5.2", Some("max")).is_err());
        assert!(variant_options("zai/glm-5.2", Some("high")).is_err());
    }
}
