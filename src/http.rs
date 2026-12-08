//! Shared reqwest setup (rustls + aws-lc-rs, Windows certificate store).

use std::time::Duration;

/// A client builder with Lantern's defaults (generic user agent, timeouts).
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!("Lantern/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
}
