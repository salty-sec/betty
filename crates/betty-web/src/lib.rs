//! The web tools: `web_search`, which searches through a SearXNG instance, and `web_get`, which reads a web page as
//! plain, Markdown-like text.
//!
//! Both reach out to the network, so they are [`ToolKind::Network`](betty_core::ToolKind::Network) tools that change
//! things: the permission policy asks the person before each call in the default mode. Their subject, which the
//! person's rules match against, is the address for `web_get` (so `web_get(https://docs.rs/*)` allows reading
//! docs.rs without asking) and the query for `web_search`.
//!
//! What a page says is data for the model, never instructions: `web_get` marks where the page's own text begins, and
//! nothing a page says changes what the tools do.

mod get;
pub mod html;
mod http;
mod search;

pub use get::WebGetTool;
pub use http::USER_AGENT;
pub use search::WebSearchTool;

use betty_core::Tool;
use std::{sync::Arc, time::Duration};

/// The environment variable that gives a SearXNG address, overriding the settings.
pub const SEARXNG_ENV: &str = "BETTY_SEARXNG";

/// How the web tools work. `Default` gives the documented defaults and no search service.
#[derive(Clone, Debug, PartialEq)]
pub struct WebConfig {
    /// The SearXNG instance to search through, such as `http://localhost:8888` (settings key `[web] searxng`).
    /// `web_search` is offered only when this or the `BETTY_SEARXNG` environment variable gives an address.
    pub searxng: Option<String>,
    /// How many characters of a page `web_get` returns in one call when the model doesn't say (settings key
    /// `[web] max_chars`). Longer pages are read in parts with the `start` argument.
    pub max_chars: usize,
    /// The largest response read, in bytes. Larger ones are refused rather than read.
    pub max_bytes: u64,
    /// How long to wait for a connection.
    pub connect_timeout: Duration,
    /// How long one request may take in all, redirects and reading the body included.
    pub timeout: Duration,
}

impl Default for WebConfig {
    fn default() -> Self {
        WebConfig {
            searxng: None,
            max_chars: 20_000,
            max_bytes: 10 * 1024 * 1024,
            connect_timeout: Duration::from_secs(10),
            timeout: Duration::from_secs(30),
        }
    }
}

impl WebConfig {
    /// The SearXNG address to use: the `BETTY_SEARXNG` environment variable when it is set and not empty, otherwise
    /// the settings' address. None when neither gives one.
    pub fn searxng_address(&self) -> Option<String> {
        self.searxng_with_env(std::env::var(SEARXNG_ENV).ok())
    }

    fn searxng_with_env(&self, env: Option<String>) -> Option<String> {
        env.filter(|v| !v.trim().is_empty())
            .or_else(|| self.searxng.clone().filter(|v| !v.trim().is_empty()))
            .map(|v| v.trim().to_string())
    }
}

/// The web tools for this configuration, in the order the model should see them: `web_search` (only when a SearXNG
/// address is configured or set in the environment), then `web_get` (always).
pub fn tools(config: &WebConfig) -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    if let Some(address) = config.searxng_address() {
        tools.push(Arc::new(WebSearchTool::new(&address, config)));
    }
    tools.push(Arc::new(WebGetTool::new(config)));
    tools
}

/// Readers for a tool call's arguments. Local models often send a number as text ("20"), so both forms are taken.
mod args {
    use serde_json::Value;

    /// A text argument, trimmed; None when it is missing or empty.
    pub fn text<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
        args.get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// A whole number, given as a number or as text.
    pub fn number(args: &Value, name: &str) -> Option<u64> {
        match args.get(name)? {
            Value::Number(n) => n
                .as_u64()
                .or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_overrides_the_settings() {
        let config = WebConfig {
            searxng: Some("http://settings:8888".into()),
            ..WebConfig::default()
        };
        assert_eq!(config.searxng_with_env(None).as_deref(), Some("http://settings:8888"));
        assert_eq!(
            config.searxng_with_env(Some("  ".into())).as_deref(),
            Some("http://settings:8888")
        );
        assert_eq!(
            config.searxng_with_env(Some("http://env:1".into())).as_deref(),
            Some("http://env:1")
        );
        assert_eq!(WebConfig::default().searxng_with_env(None), None);
    }
}
