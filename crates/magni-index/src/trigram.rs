/// Pack 3 bytes into a 24-bit trigram key stored in `u32`.
#[inline]
pub fn pack_trigram(b0: u8, b1: u8, b2: u8) -> u32 {
    ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32)
}

/// Extract deduplicated 3-byte trigrams from a UTF-8 slice (already lowercased for case-insensitive matching).
pub fn extract_trigrams(bytes: &[u8], out: &mut Vec<u32>) {
    out.clear();
    if bytes.len() < 3 {
        return;
    }
    out.reserve(bytes.len() - 2);
    for w in bytes.windows(3) {
        out.push(pack_trigram(w[0], w[1], w[2]));
    }
    out.sort_unstable();
    out.dedup();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_deduped_trigrams() {
        let mut buf = Vec::new();
        extract_trigrams(b"banana", &mut buf);
        // ban, ana, nan, ana -> 3 unique
        assert_eq!(buf.len(), 3);
    }

    #[test]
    fn short_input_yields_empty() {
        let mut buf = Vec::new();
        extract_trigrams(b"rs", &mut buf);
        assert!(buf.is_empty());
    }
}
