// SPDX-License-Identifier: EUPL-1.2
//! Text that arrives from a server, cleaned for display.

/// A single-line label. Preserve joiners used in emoji and connected scripts.
/// Protocol lookups and edits use the original name.
pub fn clean_name(text: &str) -> String {
    let mut label = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if c.is_control()
            || c.is_whitespace()
            || matches!(c,
            '\u{061c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' |
            '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
        {
            space = !label.is_empty();
        } else {
            if space {
                label.push(' ');
                space = false;
            }
            label.push(c);
        }
    }
    label
}

#[cfg(test)]
mod tests {
    use super::clean_name;

    #[test]
    fn labels_keep_emoji_and_joining_controls() {
        for name in ["👩‍💻", "می\u{200c}خواهم", "क्\u{200d}ष"] {
            assert_eq!(clean_name(name), name);
        }
    }

    #[test]
    fn labels_fit_one_line_and_keep_their_reading_order() {
        assert_eq!(clean_name("Ada"), "Ada");
        assert_eq!(clean_name("אֲדָה"), "אֲדָה");
        assert_eq!(clean_name("∂a"), "∂a");
        assert_eq!(clean_name("Ada\u{7}Lovelace"), "Ada Lovelace");
        assert_eq!(clean_name("Ada\nLovelace\0"), "Ada Lovelace");
        assert_eq!(
            clean_name("  Countess\n of Lovelace "),
            "Countess of Lovelace"
        );
        assert_eq!(clean_name("Ada\u{202E}ecalp"), "Ada ecalp");
        assert_eq!(clean_name("Ada\u{200B}"), "Ada");
        assert_eq!(clean_name("\u{2067}Ada\u{2069}"), "Ada");
        // A name of nothing but those characters shows nothing.
        assert_eq!(clean_name("\u{202E}\u{7}"), "");
        assert_eq!(clean_name("   "), "");
        // Cleaning twice changes nothing the first pass left.
        assert_eq!(clean_name(&clean_name("Ada\u{202E}ecalp")), "Ada ecalp");
    }
}
