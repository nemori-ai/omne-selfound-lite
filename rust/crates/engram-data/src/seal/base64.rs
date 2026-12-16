//! Base64 with the standard alphabet and no padding (RFC 4648 §4, padding
//! left off): how the sealed bytes of a record are written into its JSON,
//! a third larger than the bytes rather than twice as large as hex is.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// What each byte stands for in [`ALPHABET`], or [`NOT_BASE64`].
#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "a constant is built with `as`; every index is below 64 and every byte below 256"
)]
const VALUES: [u8; 256] = {
    let mut values = [NOT_BASE64; 256];
    let mut at = 0;
    while at < ALPHABET.len() {
        values[ALPHABET[at] as usize] = at as u8;
        at += 1;
    }
    values
};

const NOT_BASE64: u8 = 0xff;

/// `bytes` in base64, without padding.
pub(super) fn encode(bytes: &[u8]) -> String {
    let mut text = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let joined = chunk.iter().enumerate().fold(0u32, |joined, (at, byte)| {
            joined | (u32::from(*byte) << (16 - 8 * at))
        });
        for at in 0..=chunk.len() {
            let sextet = u8::try_from((joined >> (18 - 6 * at)) & 0x3f).expect("six bits");
            text.push(ALPHABET[usize::from(sextet)]);
        }
    }
    String::from_utf8(text).expect("the alphabet is ASCII")
}

/// The bytes `text` holds, when it is base64 without padding.
pub(super) fn decode(text: &str) -> Option<Vec<u8>> {
    let symbols = text.as_bytes();
    if symbols.len() % 4 == 1 {
        return None;
    }
    let mut bytes = Vec::with_capacity(symbols.len() / 4 * 3 + 2);
    for chunk in symbols.chunks(4) {
        let mut joined = 0u32;
        for (at, symbol) in chunk.iter().enumerate() {
            let value = VALUES[usize::from(*symbol)];
            if value == NOT_BASE64 {
                return None;
            }
            joined |= u32::from(value) << (18 - 6 * at);
        }
        let whole = chunk.len() - 1;
        for at in 0..whole {
            bytes.push(u8::try_from((joined >> (16 - 8 * at)) & 0xff).expect("eight bits"));
        }
        // The bits a short chunk does not use are zero, as an encoder
        // writes them: otherwise two texts would decode to the same bytes.
        if joined & ((1 << (24 - 8 * whole)) - 1) != 0 {
            return None;
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    /// The examples of RFC 4648 §10, with the padding left off.
    #[test]
    fn the_rfc_examples_encode_and_decode() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg"),
            ("fo", "Zm8"),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg"),
            ("fooba", "Zm9vYmE"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(encode(plain.as_bytes()), coded, "{plain:?}");
            assert_eq!(decode(coded), Some(plain.as_bytes().to_vec()), "{coded:?}");
        }
    }

    #[test]
    fn every_byte_value_and_length_comes_back() {
        let bytes: Vec<u8> = (0..=255u8).collect();
        for length in 0..bytes.len() {
            assert_eq!(
                decode(&encode(&bytes[..length])),
                Some(bytes[..length].to_vec())
            );
        }
    }

    #[test]
    fn what_is_not_base64_does_not_decode() {
        for text in ["A", "Z", "Zg=", "Zh", "Zm9v!", "Zm9vA", "Zm9vY"] {
            assert_eq!(decode(text), None, "{text:?}");
        }
    }
}
