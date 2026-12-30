use std::borrow::Cow;

use icu_normalizer::ComposingNormalizerBorrowed;

/// The text with each accented letter as one character (Unicode NFC).
///
/// macOS stores "é" or "ガ" in file names, and so in window titles, as a letter and a
/// separate mark, while a keyboard types one character. They look the same, so a rule has
/// to match both: patterns and the values they are matched against are both composed.
pub fn composed(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text);
    }
    ComposingNormalizerBorrowed::new_nfc().normalize(text)
}
