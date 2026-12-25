// SPDX-License-Identifier: GPL-3.0-or-later
//! Client-side strings. A language belongs to a view, never to the process or IPC.
#![forbid(unsafe_code)]

mod catalog;

pub use catalog::Message;
use icu_locale_core::locale;
use icu_plurals::PluralRules;
pub use icu_plurals::{PluralCategory, PluralOperands};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    En,
    Ru,
}

impl Language {
    pub fn from_tag(tag: &str) -> Self {
        match tag.split(['-', '_', '.']).next() {
            Some(s) if s.eq_ignore_ascii_case("ru") => Self::Ru,
            _ => Self::En,
        }
    }

    pub const fn text(self, key: Message) -> &'static str {
        catalog::text(self, key)
    }

    /// ICU4X uses compiled CLDR data. Decimal strings retain visible zeros.
    pub fn cardinal(self, count: impl Into<PluralOperands>) -> PluralCategory {
        let locale = match self {
            Self::Ru => locale!("ru"),
            Self::En => locale!("en"),
        };
        PluralRules::try_new_cardinal(locale.into())
            .map(|r| r.category_for(count))
            .unwrap_or(PluralCategory::Other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PluralCategory::*;

    fn extract_placeholders(s: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut rest = s;
        while let Some(open) = rest.find('{') {
            rest = &rest[open..];
            let Some(close) = rest.find('}') else {
                break;
            };
            out.push(&rest[..=close]);
            rest = &rest[close + 1..];
        }
        out.sort_unstable();
        out
    }

    #[test]
    fn catalogs_and_fallback() {
        for &key in catalog::KEYS {
            for lang in [Language::En, Language::Ru] {
                assert!(!lang.text(key).trim().is_empty());
            }
            assert_eq!(
                extract_placeholders(Language::En.text(key)),
                extract_placeholders(Language::Ru.text(key)),
                "placeholder mismatch for {key:?}"
            );
        }
        for tag in ["ru", "RU-ru", "ru_RU.UTF-8"] {
            assert_eq!(Language::from_tag(tag), Language::Ru);
        }
        for tag in ["en", "en-US", "unknown", "rust", ""] {
            assert_eq!(Language::from_tag(tag), Language::En);
        }
    }

    #[test]
    fn cldr_cardinals() -> Result<(), Box<dyn std::error::Error>> {
        for (n, expected) in [
            (0, Many),
            (1, One),
            (2, Few),
            (4, Few),
            (5, Many),
            (11, Many),
            (12, Many),
            (14, Many),
            (21, One),
            (22, Few),
            (101, One),
            (111, Many),
            (-23, Few),
        ] {
            assert_eq!(Language::Ru.cardinal(n), expected, "{n}");
            assert_eq!(Language::En.cardinal(n), if n == 1 { One } else { Other });
        }
        for n in ["1.0", "1.5", "2.00"] {
            for lang in [Language::Ru, Language::En] {
                assert_eq!(lang.cardinal(&n.parse::<fixed_decimal::Decimal>()?), Other);
            }
        }
        Ok(())
    }
}
