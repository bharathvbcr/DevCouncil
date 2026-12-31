//! Splits text into pieces a keyboard event can carry, never inside a glyph.
//!
//! After `events.rs` in Jarvis's `desktop/crates/jarvis-policy-gate`.

/// Maximum UTF-16 code units per typed input chunk.
pub const TYPE_CHUNK: usize = 20;

/// Splits `text` into grapheme clusters: combining marks, ZWJ sequences,
/// variation selectors, skin tones, keycaps, tag sequences, CRLF and flag
/// pairs stay whole.
pub fn clusters(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let (head, tail) = rest.split_at(cluster_len(rest));
        out.push(head);
        rest = tail;
    }
    out
}

/// Bytes in the first cluster of `text`; at least one character when there is one.
fn cluster_len(text: &str) -> usize {
    let mut chars = text.chars().peekable();
    let Some(first) = chars.next() else {
        return 0;
    };
    let mut len = first.len_utf8();
    if first == '\r' {
        return len + usize::from(chars.next() == Some('\n'));
    }
    if is_regional_indicator(first) {
        if let Some(second) = chars.next_if(|c| is_regional_indicator(*c)) {
            len += second.len_utf8();
        }
    }
    loop {
        while let Some(c) = chars.next_if(|c| is_cluster_extender(*c)) {
            len += c.len_utf8();
        }
        let Some(joiner) = chars.next_if_eq(&'\u{200D}') else {
            return len;
        };
        len += joiner.len_utf8();
        if let Some(joined) = chars.next() {
            len += joined.len_utf8();
        }
    }
}

/// Packs whole clusters into chunks of at most [`TYPE_CHUNK`] UTF-16 units. A
/// cluster longer than that is a chunk of its own.
pub fn type_chunks(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut end, mut units) = (0, 0, 0);
    for cluster in clusters(text) {
        let n = cluster.encode_utf16().count();
        if end > start && units + n > TYPE_CHUNK {
            out.extend(text.get(start..end));
            start = end;
            units = 0;
        }
        end += cluster.len();
        units += n;
    }
    if end > start {
        out.extend(text.get(start..end));
    }
    out
}

fn is_regional_indicator(c: char) -> bool {
    matches!(c as u32, 0x1F1E6..=0x1F1FF)
}

fn is_cluster_extender(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x0900..=0x0903
            | 0x093A..=0x094F
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF
            | 0xE0020..=0xE007F
            | 0xE0100..=0xE01EF
    )
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn clusters_group_combining_zwj_vs_skin_tone_and_flags() {
        assert!(clusters("").is_empty());
        assert_eq!(clusters("e\u{0301}x"), vec!["e\u{0301}", "x"]);
        assert_eq!(clusters("🇺🇸🇬🇧🇯🇵"), vec!["🇺🇸", "🇬🇧", "🇯🇵"]);
        assert_eq!(clusters("👨‍👩‍👧‍👦!"), vec!["👨‍👩‍👧‍👦", "!"]);
        assert_eq!(clusters("👩‍💻👍🏽"), vec!["👩‍💻", "👍🏽"]);
        assert_eq!(clusters("🏳️‍🌈a"), vec!["🏳️‍🌈", "a"]);
        assert_eq!(
            clusters("1\u{FE0F}\u{20E3}b"),
            vec!["1\u{FE0F}\u{20E3}", "b"]
        );
        assert_eq!(clusters("a\r\nb"), vec!["a", "\r\n", "b"]);
    }

    #[test]
    fn type_chunks_respects_type_chunk_20_utf16_without_splitting_glyphs() {
        assert!(type_chunks("").is_empty());

        // 25 ASCII chars -> 20 + 5
        let ascii = "a".repeat(25);
        assert_eq!(
            type_chunks(&ascii),
            vec!["a".repeat(20).as_str(), "a".repeat(5).as_str()]
        );

        // 19 ASCII + 1 flag (4 UTF-16 units) -> 19 + flag
        let boundary = format!("{}🇺🇸", "a".repeat(19));
        let chunks = type_chunks(&boundary);
        assert_eq!(chunks, vec!["a".repeat(19).as_str(), "🇺🇸"]);
        assert_eq!(chunks.concat(), boundary);

        // 18 ASCII + combining é (2 UTF-16 units) -> fits in 1 chunk of 20
        let exact = format!("{}e\u{0301}", "a".repeat(18));
        assert_eq!(type_chunks(&exact), vec![exact.as_str()]);

        // 15 ASCII + family emoji (11 UTF-16 units) -> splits before family emoji
        let family = format!("{}👨‍👩‍👧‍👦", "a".repeat(15));
        let chunks = type_chunks(&family);
        assert_eq!(chunks, vec!["a".repeat(15).as_str(), "👨‍👩‍👧‍👦"]);

        // Single oversized grapheme (>20 UTF-16 units) stays intact
        let huge_zwj = "👨\u{200D}👩\u{200D}👧\u{200D}👦\u{200D}👨\u{200D}👩\u{200D}👧\u{200D}👦";
        let chunks = type_chunks(huge_zwj);
        assert_eq!(chunks, vec![huge_zwj]);
        for odd in [
            "\u{200D}",
            "a\u{200D}",
            "\u{0301}",
            "\r",
            "\n\r",
            "🇺",
            "\u{200D}\u{200D}x",
        ] {
            assert_eq!(type_chunks(odd).concat(), odd);
        }
    }
}
