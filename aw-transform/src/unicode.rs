use std::borrow::Cow;

use icu_normalizer::{ComposingNormalizerBorrowed, DecomposingNormalizerBorrowed};

/// The text with each accented letter as one character (Unicode NFC).
///
/// macOS stores "é" or "ガ" in file names, and so in window titles, as a letter and a
/// separate mark, while a keyboard types one character. They look the same, so a rule has
/// to match both. How a caller does that is its own choice: category rules compose the
/// pattern and the value, privacy rules leave the pattern as it is.
pub fn composed(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text);
    }
    ComposingNormalizerBorrowed::new_nfc().normalize(text)
}

/// The text with each accent as a separate mark (Unicode NFD), see [`composed`].
pub fn decomposed(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text);
    }
    DecomposingNormalizerBorrowed::new_nfd().normalize(text)
}

/// The forms of a value in which a rule may match it.
///
/// The first is the composed text. If it has other spaces than the one on the keyboard, or
/// invisible characters, the second is the text as somebody would type it. The first stays,
/// so that a rule that names such a character (`\xa0`, or "." for an invisible one) keeps
/// matching.
pub(crate) fn forms(text: &str) -> impl Iterator<Item = Cow<'_, str>> {
    let text = composed(text);
    let typed = as_typed(&text).map(Cow::Owned);
    std::iter::once(text).chain(typed)
}

/// `None` if that is the text itself.
fn as_typed(text: &str) -> Option<String> {
    if text.is_ascii() || !text.chars().any(|c| is_other_space(c) || is_invisible(c)) {
        return None;
    }
    let typed: String = text
        .chars()
        .filter(|c| !is_invisible(*c))
        .map(|c| if is_other_space(c) { ' ' } else { c })
        .collect();
    // A mark can stand next to its letter only now
    Some(composed(&typed).into_owned())
}

/// Spaces that look like the one on the keyboard: "105\u{a0}x\u{a0}148\u{a0}mm"
fn is_other_space(c: char) -> bool {
    matches!(
        c,
        '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

/// Characters nobody sees: "Microsoft\u{200b} Edge", "\u{200e}WhatsApp" on a Mac. The joiners
/// U+200C and U+200D are not among them, they change how the letters around them look.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}
