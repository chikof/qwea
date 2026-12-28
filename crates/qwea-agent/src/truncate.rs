use std::borrow::Cow;

/// `s` unchanged when it fits in `max` bytes, else its first and last `max / 2` bytes (cut at
/// character boundaries) around a note that counts the bytes left out.
pub(crate) fn head_tail(s: &str, max: usize) -> Cow<'_, str> {
    if s.len() <= max {
        return Cow::Borrowed(s);
    }
    let half = max / 2;
    let mut head = half;
    while !s.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = s.len() - half;
    while !s.is_char_boundary(tail) {
        tail += 1;
    }
    Cow::Owned(format!(
        "{}\n… [{} bytes omitted] …\n{}",
        &s[..head],
        tail - head,
        &s[tail..]
    ))
}

#[cfg(test)]
mod test {
    use std::borrow::Cow;

    use super::head_tail;

    #[test]
    fn short_text_is_borrowed() {
        assert!(matches!(head_tail("abcd", 4), Cow::Borrowed("abcd")));
    }

    #[test]
    fn omitted_count_is_exact() {
        let s = "0123456789";
        assert_eq!(head_tail(s, 4), "01\n… [6 bytes omitted] …\n89");
    }

    #[test]
    fn cuts_at_character_boundaries() {
        // Each `é` is 2 bytes; byte 3 and byte 7 fall inside a character.
        let s = "éééééé";
        let out = head_tail(s, 6);
        assert_eq!(out, "é\n… [8 bytes omitted] …\né");
    }
}
