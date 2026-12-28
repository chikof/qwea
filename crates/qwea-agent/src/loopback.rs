use std::net::IpAddr;

use reqwest::Url;

/// Whether `url` points at this machine: `localhost` or a loopback IP address.
#[must_use]
pub fn is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|h| {
        h.eq_ignore_ascii_case("localhost")
            || h.trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

#[cfg(test)]
mod test {
    use reqwest::Url;

    use super::is_loopback;

    #[test]
    fn loopback_detection() {
        for (u, want) in [
            ("http://127.0.0.2:1", true),
            ("http://[::1]:1", true),
            ("http://LOCALHOST:1", true),
            ("http://10.0.0.1:1", false),
            ("http://example.com", false),
        ] {
            let url = Url::parse(u).expect("url");
            assert_eq!(is_loopback(&url), want, "{u}");
        }
    }
}
