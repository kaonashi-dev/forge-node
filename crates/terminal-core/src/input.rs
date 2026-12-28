use domain::TermModes;

/// Wrap bracketed paste and remove embedded terminators, including nested ones.
/// Without bracketed mode, send the text verbatim.
#[must_use]
pub fn paste(text: &str, modes: &TermModes) -> Vec<u8> {
    if modes.bracketed_paste {
        let mut v = Vec::with_capacity(text.len() + 12);
        v.extend_from_slice(b"\x1b[200~");
        for byte in text.bytes() {
            v.push(byte);
            if v.ends_with(b"\x1b[201~") {
                v.truncate(v.len() - 6);
            }
        }
        v.extend_from_slice(b"\x1b[201~");
        v
    } else {
        text.as_bytes().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracketed_vs_plain_paste() {
        let mut m = TermModes::default();
        assert_eq!(paste("hi", &m), b"hi");

        m.bracketed_paste = true;
        assert_eq!(paste("hi", &m), b"\x1b[200~hi\x1b[201~");
        assert_eq!(paste("a\x1b[201~b", &m), b"\x1b[200~ab\x1b[201~");
        assert_eq!(paste("a\x1b[20\x1b[201~1~b", &m), b"\x1b[200~ab\x1b[201~");
    }
}
