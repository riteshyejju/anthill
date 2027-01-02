pub mod anthropic;
pub mod gemini;
pub mod openai_compat;

use anthill_core::{AnthillError, ProviderKind, Result};

use crate::LlmProvider;

pub use anthropic::AnthropicProvider;
pub use gemini::GeminiProvider;
pub use openai_compat::OpenAiCompatProvider;

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Construct an [`LlmProvider`] from configuration and standard environment variables.
pub fn build_provider(kind: ProviderKind, base_url: Option<&str>) -> Result<Box<dyn LlmProvider>> {
    let base_url = base_url.map(str::to_string);
    match kind {
        ProviderKind::OpenaiCompat => {
            let api_key = non_empty_env("OPENAI_API_KEY");
            Ok(Box::new(OpenAiCompatProvider::new(api_key, base_url)?))
        }
        ProviderKind::Anthropic => {
            let api_key = non_empty_env("ANTHROPIC_API_KEY").ok_or_else(|| {
                AnthillError::Provider("ANTHROPIC_API_KEY environment variable is not set".into())
            })?;
            Ok(Box::new(AnthropicProvider::new(api_key, base_url)?))
        }
        ProviderKind::Gemini => {
            let api_key = non_empty_env("GEMINI_API_KEY")
                .or_else(|| non_empty_env("GOOGLE_API_KEY"))
                .ok_or_else(|| {
                    AnthillError::Provider(
                        "GEMINI_API_KEY or GOOGLE_API_KEY environment variable is not set".into(),
                    )
                })?;
            Ok(Box::new(GeminiProvider::new(api_key, base_url)?))
        }
    }
}
