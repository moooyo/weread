use std::ops::{Deref, DerefMut};
use std::sync::OnceLock;

pub use kindle_ime::{Candidate, InputIntent, InputLanguage, InputLimitError, MAX_COMPOSITION};

const PAGE_SIZE: usize = 5;

pub const SEARCH_INPUT_SCALARS: usize = 4096;
pub const THOUGHT_INPUT_SCALARS: usize = 16_384;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputPurpose {
    #[default]
    Search,
    Thought,
}

impl InputPurpose {
    pub fn maximum_scalars(self) -> usize {
        match self {
            Self::Search => SEARCH_INPUT_SCALARS,
            Self::Thought => THOUGHT_INPUT_SCALARS,
        }
    }
}

fn bundled_dictionary() -> &'static kindle_ime::Dictionary {
    static DICTIONARY: OnceLock<kindle_ime::Dictionary> = OnceLock::new();
    DICTIONARY.get_or_init(|| {
        let raw = std::str::from_utf8(kindle_fonts::cold_deferred_bytes!(
            "../third_party/kindle-dev-kit/assets/pinyin/dictionary.tsv"
        ))
        .expect("Bundled pinyin dictionary is valid UTF-8");
        kindle_ime::Dictionary::from_tsv(raw)
    })
}

#[derive(Clone, Debug)]
pub struct PinyinInput {
    inner: kindle_ime::PinyinInput,
    purpose: InputPurpose,
    initialization_rejected: bool,
}

impl Default for PinyinInput {
    fn default() -> Self {
        Self::empty(InputPurpose::Search)
    }
}

impl Deref for PinyinInput {
    type Target = kindle_ime::PinyinInput;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for PinyinInput {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl PinyinInput {
    /// Existing Search callers use the smaller purpose allowance. A rejected
    /// initialization owns no copy of the oversized source and cannot submit
    /// an empty replacement until an explicit clear or admitted edit repairs it.
    pub fn new(query: impl AsRef<str>) -> Self {
        Self::for_purpose(query.as_ref(), InputPurpose::Search).unwrap_or_else(|_| Self {
            initialization_rejected: true,
            ..Self::default()
        })
    }

    pub fn empty(purpose: InputPurpose) -> Self {
        let inner = kindle_ime::PinyinInput::new_with_limit("", purpose.maximum_scalars())
            .with_page_size(PAGE_SIZE);
        Self {
            inner,
            purpose,
            initialization_rejected: false,
        }
    }

    /// Inspect a borrowed source before materializing the editable field.
    pub fn for_purpose(query: &str, purpose: InputPurpose) -> Result<Self, InputLimitError> {
        let maximum = purpose.maximum_scalars();
        if checked_scalar_count(query, maximum).is_none() {
            return Err(InputLimitError {
                maximum_scalars: maximum,
            });
        }
        let mut input = Self::empty(purpose);
        let admitted = input.set_query(query);
        debug_assert!(admitted);
        Ok(input)
    }

    pub fn purpose(&self) -> InputPurpose {
        self.purpose
    }

    pub fn set_purpose(&mut self, purpose: InputPurpose) -> bool {
        if self.initialization_rejected {
            return false;
        }
        let maximum = if self.purpose == purpose {
            self.inner
                .scalar_limit()
                .unwrap_or_else(|| purpose.maximum_scalars())
        } else {
            purpose.maximum_scalars()
        };
        if !self.inner.set_scalar_limit(Some(maximum)) {
            return false;
        }
        self.purpose = purpose;
        true
    }

    pub fn is_admitted(&self) -> bool {
        !self.initialization_rejected && self.inner.is_admitted()
    }

    pub fn query_revision(&self) -> u64 {
        self.inner.query_revision()
    }

    /// Rejection keeps the previous draft, composition and candidate page.
    pub fn set_query(&mut self, value: impl AsRef<str>) -> bool {
        self.set_query_for_purpose(value.as_ref(), self.purpose)
    }

    pub fn set_query_for_purpose(&mut self, value: &str, purpose: InputPurpose) -> bool {
        let maximum = if self.purpose == purpose {
            self.inner
                .scalar_limit()
                .unwrap_or_else(|| purpose.maximum_scalars())
        } else {
            purpose.maximum_scalars()
        };
        if checked_scalar_count(value, maximum).is_none() {
            return false;
        }
        let _ = self.inner.set_scalar_limit(None);
        let admitted = self.inner.set_query(value);
        debug_assert!(admitted);
        let limit_ok = self.inner.set_scalar_limit(Some(maximum));
        debug_assert!(limit_ok);
        self.purpose = purpose;
        self.initialization_rejected = false;
        true
    }

    pub fn clear(&mut self) {
        self.inner.clear();
        self.initialization_rejected = false;
    }

    pub fn all_candidates(&self) -> Vec<Candidate> {
        self.inner.all_candidates(bundled_dictionary())
    }

    pub fn candidates(&self) -> Vec<String> {
        self.inner.candidates(bundled_dictionary())
    }

    pub fn candidate_page_count(&self) -> usize {
        self.inner.candidate_page_count(bundled_dictionary())
    }

    pub fn choose(&mut self, text: &str) -> bool {
        if self.initialization_rejected {
            return false;
        }
        self.inner.choose(text, bundled_dictionary())
    }

    pub fn commit_first(&mut self) -> bool {
        if self.initialization_rejected {
            return false;
        }
        self.inner.commit_first(bundled_dictionary())
    }

    #[cfg(test)]
    pub(crate) fn set_test_scalar_limit(&mut self, maximum: usize) {
        let limit = maximum.min(self.purpose.maximum_scalars());
        let ok = self.inner.set_scalar_limit(Some(limit));
        debug_assert!(ok, "test scalar limit must admit existing query");
    }

    pub fn press(&mut self, key: &str) -> InputIntent {
        if self.initialization_rejected {
            return match key {
                "clear" => {
                    self.clear();
                    InputIntent::Changed
                }
                "backspace" | "delete" | "shift" | "candidate-next" | "next_candidates"
                | "candidate-prev" | "previous_candidates" => {
                    self.inner.press(key, bundled_dictionary())
                }
                "pinyin" | "zh" | "english" | "en" | "language" | "numeric" | "numbers"
                | "space" | "period" | "submit" | "enter" | "search" => InputIntent::Rejected,
                _ => {
                    if key.chars().count() == 1 {
                        InputIntent::Rejected
                    } else {
                        InputIntent::None
                    }
                }
            };
        }
        self.inner.press(key, bundled_dictionary())
    }
}

fn checked_scalar_count(text: &str, maximum: usize) -> Option<usize> {
    let count = text.chars().take(maximum.saturating_add(1)).count();
    (count <= maximum).then_some(count)
}

#[cfg(test)]
#[path = "input_limit_tests.rs"]
mod input_limit_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn type_pinyin(value: &str) -> PinyinInput {
        let mut input = PinyinInput::default();
        for character in value.chars() {
            input.press(&character.to_string());
        }
        input
    }

    #[test]
    fn bundled_dictionary_is_substantive_and_candidates_are_not_a_mock_table() {
        assert!(bundled_dictionary().key_count() > 10_000);
        for pinyin in ["zhongguo", "dushu", "tushuguan", "weixin", "shijie"] {
            let input = type_pinyin(pinyin);
            assert!(
                input.candidates().iter().any(|text| !text.is_ascii()),
                "{pinyin}"
            );
        }
    }

    #[test]
    fn choosing_a_candidate_preserves_a_continuous_unconverted_suffix() {
        let mut input = type_pinyin("zhongguoxyz");
        let candidate = input
            .all_candidates()
            .into_iter()
            .find(|candidate| candidate.consumed == 8 && !candidate.text.is_ascii())
            .expect("Leading dictionary phrase");
        assert!(input.choose(&candidate.text));
        assert_eq!(input.composition, "xyz");
        assert!(!input.query.is_empty());
    }

    #[test]
    fn backspace_removes_composition_before_committed_unicode() {
        let mut input = PinyinInput::new("\u{4e66}");
        input.press("a");
        input.press("backspace");
        assert_eq!(input.query, "\u{4e66}");
        assert!(input.composition.is_empty());
        input.press("backspace");
        assert!(input.query.is_empty());
    }

    #[test]
    fn english_numeric_and_caps_keys_have_real_effects() {
        let mut input = PinyinInput::default();
        input.press("language");
        input.press("shift");
        input.press("a");
        input.press("numeric");
        input.press("1");
        input.press("@");
        input.press("numeric");
        assert_eq!(input.language, InputLanguage::English);
        assert_eq!(input.query, "A1@");
    }

    #[test]
    fn submission_commits_candidates_and_retains_unknown_spelling() {
        let mut input = type_pinyin("zhongguo");
        assert_eq!(input.press("submit"), InputIntent::Submit);
        assert!(input.composition.is_empty());
        assert!(!input.query.is_ascii());
        let mut unknown = type_pinyin("qzxqzx");
        assert_eq!(unknown.press("submit"), InputIntent::Submit);
        assert!(!unknown.query.is_empty());
    }

    #[test]
    fn incomplete_syllables_produce_completion_candidates_and_can_page() {
        let mut input = type_pinyin("zhongg");
        assert!(
            input
                .candidates()
                .iter()
                .any(|candidate| !candidate.is_ascii())
        );
        input.set_query("");
        input.press("s");
        assert!(input.candidate_page_count() > 1);
        let first = input.candidates();
        input.press("candidate-next");
        assert_ne!(input.candidates(), first);
    }
}
