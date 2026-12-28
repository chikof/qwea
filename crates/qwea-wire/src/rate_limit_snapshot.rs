use std::str::FromStr;
use std::time::Duration;

use http::HeaderMap;
use jiff::Timestamp;

use crate::openai_duration;

/// One rate-limit bucket: capacity, what is left and when it refills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bucket {
    /// Bucket capacity.
    pub limit: u64,
    /// Remaining in the current window.
    pub remaining: u64,
    /// When the bucket refills.
    pub reset: Timestamp,
}

/// Provider-neutral rate-limit state of one account. Each provider has its own header parser:
/// [`from_anthropic_headers`](Self::from_anthropic_headers) and
/// [`from_openai_headers`](Self::from_openai_headers).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RateLimitSnapshot {
    /// Requests per minute bucket.
    pub requests: Option<Bucket>,
    /// Input (or combined) tokens per minute bucket.
    pub input_tokens: Option<Bucket>,
    /// Output tokens per minute bucket.
    pub output_tokens: Option<Bucket>,
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name)?.to_str().ok()
}

/// `limit`, `remaining` and `reset` header names of one bucket.
type BucketHeaders = [&'static str; 3];

const REQUESTS: BucketHeaders = [
    "anthropic-ratelimit-requests-limit",
    "anthropic-ratelimit-requests-remaining",
    "anthropic-ratelimit-requests-reset",
];
const INPUT_TOKENS: BucketHeaders = [
    "anthropic-ratelimit-input-tokens-limit",
    "anthropic-ratelimit-input-tokens-remaining",
    "anthropic-ratelimit-input-tokens-reset",
];
const OUTPUT_TOKENS: BucketHeaders = [
    "anthropic-ratelimit-output-tokens-limit",
    "anthropic-ratelimit-output-tokens-remaining",
    "anthropic-ratelimit-output-tokens-reset",
];

fn bucket(h: &HeaderMap, [limit, remaining, reset]: BucketHeaders) -> Option<Bucket> {
    Some(Bucket {
        limit: header(h, limit)?.trim().parse().ok()?,
        remaining: header(h, remaining)?.trim().parse().ok()?,
        reset: Timestamp::from_str(header(h, reset)?.trim()).ok()?,
    })
}

impl RateLimitSnapshot {
    /// Read the three `anthropic-ratelimit-*` buckets; a bucket with any header missing or unparsable is `None`.
    #[must_use]
    pub fn from_anthropic_headers(h: &HeaderMap) -> RateLimitSnapshot {
        RateLimitSnapshot {
            requests: bucket(h, REQUESTS),
            input_tokens: bucket(h, INPUT_TOKENS),
            output_tokens: bucket(h, OUTPUT_TOKENS),
        }
    }

    /// Read the `x-ratelimit-{limit,remaining,reset}-{requests,tokens}` headers of OpenAI. Their
    /// `reset` is a duration from `now` (`6m0s`, `1s`, `120ms`), not a timestamp. OpenAI has one
    /// combined tokens bucket (input plus output), which maps to `input_tokens`;
    /// `output_tokens` stays `None`. A bucket with any header missing or unparsable is `None`.
    #[must_use]
    pub fn from_openai_headers(h: &HeaderMap, now: Timestamp) -> RateLimitSnapshot {
        RateLimitSnapshot {
            requests: openai_bucket(h, "requests", now),
            input_tokens: openai_bucket(h, "tokens", now),
            output_tokens: None,
        }
    }
}

fn openai_bucket(h: &HeaderMap, name: &str, now: Timestamp) -> Option<Bucket> {
    let get = |what: &str| header(h, &format!("x-ratelimit-{what}-{name}"));
    let reset = openai_duration::parse(get("reset")?)?;
    Some(Bucket {
        limit: get("limit")?.trim().parse().ok()?,
        remaining: get("remaining")?.trim().parse().ok()?,
        reset: now.checked_add(reset).ok()?,
    })
}

/// How long to wait after an OpenAI 429: `retry-after` when sent, else the reset of the bucket
/// that is empty (the later one when both are), else the sooner reset when neither header
/// reports `remaining` as 0.
#[must_use]
pub fn openai_retry_after(h: &HeaderMap) -> Option<Duration> {
    if let Some(d) = retry_after(h) {
        return Some(d);
    }
    let reset_of = |name: &str| {
        let reset = openai_duration::parse(header(h, &format!("x-ratelimit-reset-{name}"))?)?;
        let empty =
            header(h, &format!("x-ratelimit-remaining-{name}")).is_some_and(|r| r.trim() == "0");
        Some((reset, empty))
    };
    let resets: Vec<(Duration, bool)> = ["requests", "tokens"]
        .into_iter()
        .filter_map(reset_of)
        .collect();
    resets
        .iter()
        .filter(|(_, empty)| *empty)
        .map(|(d, _)| *d)
        .max()
        .or_else(|| resets.iter().map(|(d, _)| *d).min())
}

/// `retry-after` header as integer seconds. The header is not always present.
#[must_use]
pub fn retry_after(h: &HeaderMap) -> Option<Duration> {
    header(h, "retry-after")?
        .trim()
        .parse()
        .ok()
        .map(Duration::from_secs)
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use http::{HeaderMap, HeaderValue};
    use jiff::Timestamp;

    use super::{RateLimitSnapshot, openai_retry_after, retry_after};

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn complete_bucket_parses_and_incomplete_is_none() {
        let h = headers(&[
            ("anthropic-ratelimit-requests-limit", "50"),
            ("anthropic-ratelimit-requests-remaining", "49"),
            ("anthropic-ratelimit-requests-reset", "2026-10-31T10:00:00Z"),
            ("anthropic-ratelimit-input-tokens-limit", "1000"),
            ("anthropic-ratelimit-input-tokens-remaining", "10"),
        ]);
        let s = RateLimitSnapshot::from_anthropic_headers(&h);
        let r = s.requests.expect("requests bucket");
        assert_eq!((r.limit, r.remaining), (50, 49));
        assert!(s.input_tokens.is_none(), "missing reset header");
        assert!(s.output_tokens.is_none());
    }

    #[test]
    fn retry_after_seconds() {
        assert_eq!(
            retry_after(&headers(&[("retry-after", "60")])),
            Some(Duration::from_secs(60))
        );
        assert_eq!(retry_after(&headers(&[("retry-after", "soon")])), None);
        assert_eq!(retry_after(&HeaderMap::new()), None);
    }

    fn openai_headers() -> HeaderMap {
        headers(&[
            ("x-ratelimit-limit-requests", "500"),
            ("x-ratelimit-remaining-requests", "499"),
            ("x-ratelimit-reset-requests", "120ms"),
            ("x-ratelimit-limit-tokens", "30000"),
            ("x-ratelimit-remaining-tokens", "0"),
            ("x-ratelimit-reset-tokens", "6m0s"),
        ])
    }

    #[test]
    fn openai_buckets_use_durations_from_now() {
        let now: Timestamp = "2026-11-01T12:00:00Z".parse().expect("timestamp");
        let s = RateLimitSnapshot::from_openai_headers(&openai_headers(), now);
        let r = s.requests.expect("requests bucket");
        assert_eq!((r.limit, r.remaining), (500, 499));
        assert_eq!(r.reset, now + Duration::from_millis(120));
        let t = s.input_tokens.expect("tokens bucket");
        assert_eq!((t.limit, t.remaining), (30000, 0));
        assert_eq!(t.reset, now + Duration::from_secs(360));
        assert!(s.output_tokens.is_none());
        let partial = headers(&[("x-ratelimit-limit-requests", "5")]);
        assert_eq!(
            RateLimitSnapshot::from_openai_headers(&partial, now),
            RateLimitSnapshot::default()
        );
    }

    #[test]
    fn openai_retry_after_prefers_header_then_the_empty_bucket() {
        let mut h = openai_headers();
        assert_eq!(openai_retry_after(&h), Some(Duration::from_secs(360)));
        h.insert(
            "x-ratelimit-remaining-tokens",
            HeaderValue::from_static("9"),
        );
        assert_eq!(openai_retry_after(&h), Some(Duration::from_millis(120)));
        h.insert("retry-after", HeaderValue::from_static("7"));
        assert_eq!(openai_retry_after(&h), Some(Duration::from_secs(7)));
        assert_eq!(openai_retry_after(&HeaderMap::new()), None);
    }
}
