//! GET against a running router's admin API.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use qwea_agent::is_loopback;
use qwea_router::RouterConfig;
use serde::de::DeserializeOwned;

use crate::cli::RemoteArgs;
use crate::cli_error::CliError;

/// `http://<listen>`, with a wildcard listen address replaced by the matching loopback address.
pub(crate) fn default_base(listen: &str) -> String {
    match listen.parse::<SocketAddr>() {
        Ok(mut addr) => {
            if addr.ip().is_unspecified() {
                addr.set_ip(match addr.ip() {
                    IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                    IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
                });
            }
            format!("http://{addr}")
        }
        Err(_) => format!("http://{listen}"),
    }
}

/// `--key` given on the command line rather than through `QWEA_ADMIN_KEY`.
pub(crate) fn key_on_argv() -> bool {
    std::env::args_os().any(|a| a == "--key" || a.as_encoded_bytes().starts_with(b"--key="))
}

pub(crate) async fn get<T: DeserializeOwned>(
    remote: &RemoteArgs,
    config: &Path,
    path: &str,
    params: &[(&str, &str)],
) -> Result<T, CliError> {
    let key = remote.key.as_deref().ok_or(CliError::NoAdminKey)?;
    if key_on_argv() {
        eprintln!(
            "warning: --key is visible in `ps` and shell history; set QWEA_ADMIN_KEY instead"
        );
    }
    let base = match &remote.url {
        Some(u) => u.clone(),
        None => default_base(&RouterConfig::load_for_edit(config)?.server.listen),
    };
    let target = format!("{}{path}", base.trim_end_matches('/'));
    let url = reqwest::Url::parse_with_params(&target, params)
        .map_err(|e| CliError::BadUrl(format!("`{target}`: {e}")))?;
    let loopback = is_loopback(&url);
    if url.scheme() == "http" && !loopback {
        eprintln!("warning: sending the admin key over plain http to a non-loopback host");
    }
    // Redirects are refused: reqwest would forward the custom `x-api-key` header to any host.
    let mut client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30));
    if loopback {
        // A configured HTTP proxy must not swallow requests to the local router.
        client = client.no_proxy();
    }
    let request = |source| CliError::Request {
        url: url.to_string(),
        source,
    };
    let resp = client
        .build()
        .map_err(request)?
        .get(url.clone())
        .header("x-api-key", key)
        .send()
        .await
        .map_err(request)?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let message = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| text.chars().take(200).collect());
        return Err(CliError::Api {
            status: status.as_u16(),
            message,
        });
    }
    resp.json().await.map_err(CliError::BadResponse)
}

#[cfg(test)]
mod test {
    use super::default_base;

    #[test]
    fn wildcard_listen_maps_to_loopback() {
        assert_eq!(default_base("0.0.0.0:7878"), "http://127.0.0.1:7878");
        assert_eq!(default_base("[::]:7878"), "http://[::1]:7878");
        assert_eq!(default_base("10.0.0.2:7878"), "http://10.0.0.2:7878");
    }
}
