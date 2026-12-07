//! Building the provider registry: built-in providers, user-defined ones from the
//! settings, and stored credentials.

use std::sync::Arc;

use anyhow::{bail, ensure};
use zp_ai::{Api, HttpProvider, InputModality, Model, ModelCompat, ModelCost, Models, Provider};

use crate::settings::CustomProvider;

/// Context window assumed for custom models.
const CUSTOM_CONTEXT_WINDOW: u64 = 128_000;
/// Output limit assumed for custom models.
const CUSTOM_MAX_TOKENS: u64 = 16_384;

/// Checks a custom provider before it is saved; `existing` are the ids already taken.
pub fn validate_custom_provider(def: &CustomProvider, existing: &[String]) -> anyhow::Result<()> {
    ensure!(!def.id.is_empty(), "the id is empty");
    ensure!(
        def.id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_')),
        "the id may only contain a-z, 0-9, - and _"
    );
    ensure!(
        !existing.iter().any(|id| id == &def.id),
        "a provider named `{}` already exists",
        def.id
    );
    let url = def.base_url.trim();
    ensure!(
        url.starts_with("http://") || url.starts_with("https://"),
        "the base URL must start with http:// or https://"
    );
    api_of(def)?;
    for name in def.headers.keys() {
        ensure!(
            !name.is_empty() && name.chars().all(|c| c.is_ascii_graphic() && c != ':'),
            "invalid header name `{name}`"
        );
    }
    Ok(())
}

/// Whether header `name` usually carries a secret (custom provider headers are stored in
/// plain text in settings.json, unlike the API key).
pub fn looks_like_secret_header(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    matches!(name.as_str(), "authorization" | "api-key" | "x-api-key")
        || name.contains("token")
        || name.contains("secret")
}

/// A warning when an API key would travel unencrypted: `base_url` is plain http:// to a
/// host that is neither loopback nor on a private network, and `has_key`. Plain http://
/// stays allowed (local servers like Ollama and LM Studio use it).
pub fn plain_http_key_warning(base_url: &str, has_key: bool) -> Option<String> {
    let url = reqwest::Url::parse(base_url.trim()).ok()?;
    if !has_key || url.scheme() != "http" {
        return None;
    }
    let host = url.host_str()?;
    let local = match host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback(),
        Err(_) => host == "localhost" || host.ends_with(".local"),
    };
    (!local).then(|| {
        format!(
            "The API key is sent unencrypted to {host}; use https:// unless this network is trusted."
        )
    })
}

fn api_of(def: &CustomProvider) -> anyhow::Result<Api> {
    match def.api.as_deref().unwrap_or("openai-completions") {
        "openai-completions" => Ok(Api::OpenAiCompletions),
        "anthropic-messages" => Ok(Api::AnthropicMessages),
        "openai-responses" => Ok(Api::OpenAiResponses),
        other => bail!(
            "unknown API `{other}` (use openai-completions, openai-responses or anthropic-messages)"
        ),
    }
}

/// The provider described by `def`. It needs no key (local servers); a stored key is used
/// when present.
pub fn custom_provider(def: &CustomProvider) -> anyhow::Result<Arc<dyn Provider>> {
    let api = api_of(def)?;
    let base_url = def.base_url.trim().trim_end_matches('/').to_owned();
    let headers: std::collections::HashMap<String, String> = def
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let models: Vec<Model> = def
        .models
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .map(|id| Model {
            id: id.to_owned(),
            name: id.to_owned(),
            api,
            provider: def.id.clone(),
            base_url: base_url.clone(),
            reasoning: false,
            input: vec![InputModality::Text, InputModality::Image],
            cost: ModelCost::default(),
            context_window: CUSTOM_CONTEXT_WINDOW,
            max_tokens: CUSTOM_MAX_TOKENS,
            thinking_level_map: None,
            headers: headers.clone(),
            compat: ModelCompat::default(),
        })
        .collect();
    let name = if def.name.trim().is_empty() {
        def.id.clone()
    } else {
        def.name.trim().to_owned()
    };
    let mut provider =
        HttpProvider::new(def.id.clone(), name, Vec::<String>::new(), models.clone())
            .with_api_endpoint(api, base_url)
            .with_cache_compat(def.prompt_cache_key_mode, def.supports_long_cache_retention)
            .without_api_key();
    if let Some(first) = models.first() {
        provider = provider.with_default_model(first.id.clone());
    }
    Ok(Arc::new(provider))
}

/// Registers the custom providers of the settings (invalid ones are logged and skipped).
pub fn register_custom_providers(models: &Models, providers: &[CustomProvider]) {
    for def in providers {
        match custom_provider(def) {
            Ok(provider) => models.register(provider),
            Err(error) => {
                tracing::warn!(provider = %def.id, error = %format!("{error:#}"), "skipping provider")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_providers() {
        let def = CustomProvider {
            id: "local".into(),
            name: "Local LLM".into(),
            base_url: "http://localhost:11434/v1/".into(),
            api: None,
            headers: [("X-Team".to_owned(), "zp".to_owned())].into(),
            models: vec!["qwen3-coder".into(), " ".into()],
            ..Default::default()
        };
        validate_custom_provider(&def, &["openai".into()]).unwrap();
        assert!(validate_custom_provider(&def, &["local".into()]).is_err());
        for bad in [
            CustomProvider {
                id: "Bad Id".into(),
                ..def.clone()
            },
            CustomProvider {
                base_url: "localhost:1234".into(),
                ..def.clone()
            },
            CustomProvider {
                api: Some("grpc".into()),
                ..def.clone()
            },
        ] {
            assert!(validate_custom_provider(&bad, &[]).is_err(), "{bad:?}");
        }

        let models = Models::new().with_env(Arc::new(|_| None));
        register_custom_providers(&models, std::slice::from_ref(&def));
        let model = models.default_model("local").unwrap();
        assert_eq!(model.id, "qwen3-coder");
        assert!(model.supports_images());
        assert_eq!(model.base_url, "http://localhost:11434/v1");
        assert_eq!(model.headers["X-Team"], "zp");
        assert_eq!(models.models(Some("local")).len(), 1);
        // Keyless: available without credentials.
        assert_eq!(models.available_providers().len(), 1);
        assert_eq!(
            models.provider("local").unwrap().api_endpoint(),
            Some((Api::OpenAiCompletions, "http://localhost:11434/v1"))
        );
        assert!(models.remove_provider("local"));
        assert!(models.provider("local").is_none());
    }

    #[test]
    fn secret_looking_header_names() {
        for name in [
            "Authorization",
            "api-key",
            "X-API-Key",
            "X-Auth-Token",
            "x-client-secret",
            " authorization ",
        ] {
            assert!(looks_like_secret_header(name), "{name}");
        }
        for name in ["X-Team", "OpenAI-Organization", "api-version", ""] {
            assert!(!looks_like_secret_header(name), "{name}");
        }
    }

    #[test]
    fn plain_http_key_warnings() {
        let warns = |url: &str| plain_http_key_warning(url, true).is_some();
        for local in [
            "http://localhost:11434/v1",
            "http://127.0.0.1:1234/v1",
            "http://127.8.0.1/v1",
            "http://[::1]:8080/v1",
            "http://10.1.2.3/v1",
            "http://172.16.0.1/v1",
            "http://172.31.255.255/v1",
            "http://192.168.1.20:8000/v1",
            "http://gpu-box.local/v1",
            "http://LOCALHOST/v1",
        ] {
            assert!(!warns(local), "{local}");
        }
        for remote in [
            "http://llm.example.com/v1",
            "http://172.32.0.1/v1",
            "http://8.8.8.8/v1",
            "http://[2001:db8::1]/v1",
            " http://gateway.corp/v1 ",
        ] {
            assert!(warns(remote), "{remote}");
        }
        let warning = plain_http_key_warning("http://llm.example.com/v1", true).unwrap();
        assert!(warning.contains("llm.example.com"), "{warning}");
        assert_eq!(
            plain_http_key_warning("http://llm.example.com/v1", false),
            None,
            "no key"
        );
        assert_eq!(
            plain_http_key_warning("https://llm.example.com/v1", true),
            None
        );
        assert_eq!(plain_http_key_warning("not a url", true), None);
    }
}
