//! OpenRouter, on its Responses endpoint. Ids keep the vendor's slash:
//! `openrouter/meta/muse-ember-1.1:free` goes out as
//! `meta/muse-ember-1.1:free`.
//!
//! The chat endpoint would hand reasoning back only as opaque
//! `reasoning_details`, and the commentary phase not at all;
//! `/responses` carries both as the Responses wire already replays them
//! (probed live 2026-12-09). OpenRouter keeps no response state, so
//! every request is `store: false` and asks for encrypted reasoning.

use super::openai::OpenAIProvider;

/// Provider prefix, as OpenRouter spells itself.
pub const PREFIX: &str = "openrouter";
/// Where the key is read from when the configuration names none.
pub const API_KEY_ENV: &str = "ILAR_OPENROUTER_API_KEY";

const BASE_URL: &str = "https://openrouter.ai/api/v1";

/// The client for `openrouter/<vendor>/<id>` rows; `base_url` overrides
/// the published one.
pub fn provider(api_key: String, base_url: Option<String>) -> OpenAIProvider {
    OpenAIProvider::new(api_key, Some(base_url.unwrap_or_else(|| BASE_URL.into())))
        .with_prefix(PREFIX)
        .stateless()
}
