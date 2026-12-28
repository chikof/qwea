use std::time::Duration;

/// Parse a Go-style duration as OpenAI sends in `x-ratelimit-reset-*`: `6m0s`, `1s`, `120ms`,
/// `1h2m3.5s`. Units are `h`, `m`, `s`, `ms`, `us` (or `µs`) and `ns`. `None` for anything else
/// (no unit, unknown unit, empty, negative).
pub(crate) fn parse(s: &str) -> Option<Duration> {
    let mut rest = s.trim();
    if rest.is_empty() {
        return None;
    }
    let mut total = Duration::ZERO;
    while !rest.is_empty() {
        let (num, tail) = rest.split_at(rest.find(|c: char| !(c.is_ascii_digit() || c == '.'))?);
        let (unit, next) = tail.split_at(
            tail.find(|c: char| c.is_ascii_digit() || c == '.')
                .unwrap_or(tail.len()),
        );
        let secs = match unit {
            "h" => 3600.0,
            "m" => 60.0,
            "s" => 1.0,
            "ms" => 1e-3,
            "us" | "µs" => 1e-6,
            "ns" => 1e-9,
            _ => return None,
        };
        let part = Duration::try_from_secs_f64(num.parse::<f64>().ok()? * secs).ok()?;
        total = total.checked_add(part)?;
        rest = next;
    }
    Some(total)
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use super::parse;

    #[test]
    fn go_durations() {
        assert_eq!(parse("6m0s"), Some(Duration::from_secs(360)));
        assert_eq!(parse("1s"), Some(Duration::from_secs(1)));
        assert_eq!(parse("120ms"), Some(Duration::from_millis(120)));
        assert_eq!(parse("1h2m3.5s"), Some(Duration::from_millis(3_723_500)));
        assert_eq!(parse("0s"), Some(Duration::ZERO));
        assert_eq!(parse(" 17ms "), Some(Duration::from_millis(17)));
    }

    #[test]
    fn rejects_the_rest() {
        for bad in ["", "5", "s", "1d", "-1s", "1.2.3s", "1s2", "soon", "ms"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }
}
