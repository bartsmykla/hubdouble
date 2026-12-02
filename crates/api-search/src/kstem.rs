use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use foldhash::fast::FixedState;

const MAX_WORD_LEN: usize = 50;

#[derive(Clone, Copy)]
struct Entry {
    root: Option<&'static str>,
    exception: bool,
}

static DICTIONARY: LazyLock<HashMap<&'static str, Entry, FixedState>> = LazyLock::new(|| {
    let mut dictionary = HashMap::default();
    let mut section = "";
    for line in include_str!("kstem.txt").lines() {
        if line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name;
            continue;
        }
        for item in line.split_whitespace() {
            let (word, entry) = match (section, item.split_once(':')) {
                ("exception", _) => (
                    item,
                    Entry {
                        root: Some(item),
                        exception: true,
                    },
                ),
                (_, Some((word, root))) => (
                    word,
                    Entry {
                        root: Some(root),
                        exception: false,
                    },
                ),
                _ => (
                    item,
                    Entry {
                        root: None,
                        exception: false,
                    },
                ),
            };
            dictionary.insert(word, entry);
        }
    }
    dictionary
});

/// Returns the stem of a lower case word as Lucene's `KStemFilter` gives it,
/// which GitHub's search index applies to the words of issues.
pub(crate) fn kstem(term: &str) -> Cow<'_, str> {
    if term.len() <= 2 || term.len() >= MAX_WORD_LEN {
        return Cow::Borrowed(term);
    }
    if let Some(entry) = DICTIONARY.get(term) {
        return Cow::Borrowed(entry.root.unwrap_or(term));
    }
    if !term.bytes().all(|b| b.is_ascii_lowercase()) {
        return Cow::Borrowed(term);
    }
    let mut stemmer = Stemmer {
        word: term.as_bytes().to_vec(),
        len: term.len(),
        j: 0,
        k: isize::try_from(term.len()).unwrap_or(isize::MAX) - 1,
        matched: None,
    };
    stemmer.run();
    match stemmer.matched.and_then(|entry| entry.root) {
        Some(root) => Cow::Borrowed(root),
        None if stemmer.current() == term => Cow::Borrowed(term),
        None => Cow::Owned(stemmer.current().to_owned()),
    }
}

struct Stemmer {
    word: Vec<u8>,
    len: usize,
    j: isize,
    k: isize,
    matched: Option<Entry>,
}

impl Stemmer {
    fn run(&mut self) {
        let inflections: [fn(&mut Self); 9] = [
            Self::plural,
            Self::past_tense,
            Self::aspect,
            Self::ity_endings,
            Self::ness_endings,
            Self::ion_endings,
            Self::er_and_or_endings,
            Self::ly_endings,
            Self::al_endings,
        ];
        for step in inflections {
            step(self);
            if self.matched.is_some() {
                return;
            }
        }
        self.word_in_dict();
        let derivations: [fn(&mut Self); 7] = [
            Self::ive_endings,
            Self::ize_endings,
            Self::ment_endings,
            Self::ble_endings,
            Self::ism_endings,
            Self::ic_endings,
            Self::ncy_endings,
        ];
        for step in derivations {
            step(self);
            if self.matched.is_some() {
                return;
            }
        }
        self.nce_endings();
    }

    fn current(&self) -> &str {
        std::str::from_utf8(&self.word[..self.len]).unwrap_or_default()
    }

    fn length(&self) -> isize {
        isize::try_from(self.len).unwrap_or(isize::MAX)
    }

    fn ch(&self, at: isize) -> u8 {
        usize::try_from(at)
            .ok()
            .and_then(|at| self.word.get(at))
            .copied()
            .unwrap_or(0)
    }

    fn set(&mut self, at: isize, c: u8) {
        if let Some(slot) = usize::try_from(at)
            .ok()
            .and_then(|at| self.word.get_mut(at))
        {
            *slot = c;
        }
    }

    fn set_len(&mut self, len: isize) {
        self.len = usize::try_from(len).unwrap_or(0);
        if self.len > self.word.len() {
            self.word.resize(self.len, 0);
        }
    }

    fn write(&mut self, c: u8) {
        match self.word.get_mut(self.len) {
            Some(slot) => *slot = c,
            None => self.word.push(c),
        }
        self.len += 1;
    }

    fn append(&mut self, s: &str) {
        for c in s.bytes() {
            self.write(c);
        }
    }

    fn is_cons(&self, at: isize) -> bool {
        match self.ch(at) {
            b'a' | b'e' | b'i' | b'o' | b'u' => false,
            b'y' if at != 0 => !self.is_cons(at - 1),
            _ => true,
        }
    }

    fn double_c(&self, at: isize) -> bool {
        at >= 1 && self.ch(at) == self.ch(at - 1) && self.is_cons(at)
    }

    fn vowel_in_stem(&self) -> bool {
        (0..=self.j).any(|at| !self.is_cons(at))
    }

    fn ends(&mut self, suffix: &[u8]) -> bool {
        let n = isize::try_from(suffix.len()).unwrap_or(isize::MAX);
        if n > self.k {
            return false;
        }
        let start = self.k - n + 1;
        if (0..n).all(|i| self.ch(start + i) == suffix[usize::try_from(i).unwrap_or(0)]) {
            self.j = self.k - n;
            return true;
        }
        false
    }

    fn ends_in_word(&mut self, suffix: &[u8]) -> bool {
        let n = isize::try_from(suffix.len()).unwrap_or(isize::MAX);
        if n > self.k {
            return false;
        }
        let start = self.length() - n;
        self.j = self.k;
        if (0..n).all(|i| self.ch(start + i) == suffix[usize::try_from(i).unwrap_or(0)]) {
            self.j = start - 1;
            return true;
        }
        false
    }

    fn lookup(&mut self) -> bool {
        self.matched = DICTIONARY.get(self.current()).copied();
        self.matched.is_some()
    }

    fn word_in_dict(&mut self) -> Option<Entry> {
        if self.matched.is_some() {
            return self.matched;
        }
        let entry = DICTIONARY.get(self.current()).copied();
        if entry.is_some_and(|e| !e.exception) {
            self.matched = entry;
        }
        entry
    }

    fn found_rule_word(&mut self) -> bool {
        self.word_in_dict().is_some_and(|e| !e.exception)
    }

    fn set_suffix(&mut self, suffix: &str) {
        self.set_len(self.j + 1);
        self.append(suffix);
        self.k = self.j + isize::try_from(suffix.len()).unwrap_or(0);
    }

    fn plural(&mut self) {
        if self.ch(self.k) != b's' {
            return;
        }
        if self.ends(b"ies") {
            self.set_len(self.j + 3);
            self.k -= 1;
            if self.lookup() {
                return;
            }
            self.k += 1;
            self.write(b's');
            self.set_suffix("y");
            self.lookup();
        } else if self.ends(b"es") {
            self.set_len(self.j + 2);
            self.k -= 1;
            let try_e = self.j > 0 && !(self.ch(self.j) == b's' && self.ch(self.j - 1) == b's');
            if try_e && self.lookup() {
                return;
            }
            self.set_len(self.j + 1);
            self.k -= 1;
            if self.lookup() {
                return;
            }
            self.write(b'e');
            self.k += 1;
            if !try_e {
                self.lookup();
            }
        } else if self.len > 3 && self.ch(self.k - 1) != b's' && !self.ends(b"ous") {
            self.set_len(self.k);
            self.k -= 1;
            self.lookup();
        }
    }

    fn past_tense(&mut self) {
        if self.len <= 4 {
            return;
        }
        if self.ends(b"ied") {
            self.set_len(self.j + 3);
            self.k -= 1;
            if self.lookup() {
                return;
            }
            self.k += 1;
            self.write(b'd');
            self.set_suffix("y");
            self.lookup();
            return;
        }
        if self.ends(b"ed") && self.vowel_in_stem() {
            self.set_len(self.j + 2);
            self.k = self.j + 1;
            if self.found_rule_word() {
                return;
            }
            self.set_len(self.j + 1);
            self.k = self.j;
            if self.lookup() {
                return;
            }
            if self.double_c(self.k) {
                self.set_len(self.k);
                self.k -= 1;
                if self.lookup() {
                    return;
                }
                self.write(self.ch(self.k));
                self.k += 1;
                self.lookup();
                return;
            }
            if self.ch(0) == b'u' && self.ch(1) == b'n' {
                self.append("ed");
                self.k += 2;
                return;
            }
            self.set_len(self.j + 1);
            self.write(b'e');
            self.k = self.j + 1;
        }
    }

    fn aspect(&mut self) {
        if self.len <= 5 {
            return;
        }
        if self.ends(b"ing") && self.vowel_in_stem() {
            self.set(self.j + 1, b'e');
            self.set_len(self.j + 2);
            self.k = self.j + 1;
            if self.found_rule_word() {
                return;
            }
            self.set_len(self.k);
            self.k -= 1;
            if self.lookup() {
                return;
            }
            if self.double_c(self.k) {
                self.k -= 1;
                self.set_len(self.k + 1);
                if self.lookup() {
                    return;
                }
                self.write(self.ch(self.k));
                self.k += 1;
                self.lookup();
                return;
            }
            if self.j > 0 && self.is_cons(self.j) && self.is_cons(self.j - 1) {
                self.k = self.j;
                self.set_len(self.k + 1);
                return;
            }
            self.set_len(self.j + 1);
            self.write(b'e');
            self.k = self.j + 1;
        }
    }

    fn ity_endings(&mut self) {
        let old_k = self.k;
        if !self.ends(b"ity") {
            return;
        }
        self.set_len(self.j + 1);
        self.k = self.j;
        if self.lookup() {
            return;
        }
        self.write(b'e');
        self.k = self.j + 1;
        if self.lookup() {
            return;
        }
        self.set(self.j + 1, b'i');
        self.append("ty");
        self.k = old_k;
        let (before, last) = (self.ch(self.j - 1), self.ch(self.j));
        if self.j > 0 && before == b'i' && last == b'l' {
            self.set_len(self.j - 1);
            self.append("le");
            self.k = self.j;
            self.lookup();
            return;
        }
        if self.j > 0 && before == b'i' && last == b'v' {
            self.set_len(self.j + 1);
            self.write(b'e');
            self.k = self.j + 1;
            self.lookup();
            return;
        }
        if self.j > 0 && before == b'a' && last == b'l' {
            self.set_len(self.j + 1);
            self.k = self.j;
            self.lookup();
            return;
        }
        if self.lookup() {
            return;
        }
        self.set_len(self.j + 1);
        self.k = self.j;
    }

    fn nce_endings(&mut self) {
        let old_k = self.k;
        if !self.ends(b"nce") {
            return;
        }
        let c = self.ch(self.j);
        if c != b'e' && c != b'a' {
            return;
        }
        self.set_len(self.j);
        self.write(b'e');
        self.k = self.j;
        if self.lookup() {
            return;
        }
        self.set_len(self.j);
        self.k = self.j - 1;
        if self.lookup() {
            return;
        }
        self.write(c);
        self.append("nce");
        self.k = old_k;
    }

    fn ness_endings(&mut self) {
        if self.ends(b"ness") {
            self.set_len(self.j + 1);
            self.k = self.j;
            if self.ch(self.j) == b'i' {
                self.set(self.j, b'y');
            }
            self.lookup();
        }
    }

    fn ism_endings(&mut self) {
        if self.ends(b"ism") {
            self.set_len(self.j + 1);
            self.k = self.j;
            self.lookup();
        }
    }

    fn ment_endings(&mut self) {
        let old_k = self.k;
        if self.ends(b"ment") {
            self.set_len(self.j + 1);
            self.k = self.j;
            if self.lookup() {
                return;
            }
            self.append("ment");
            self.k = old_k;
        }
    }

    fn ize_endings(&mut self) {
        let old_k = self.k;
        if !self.ends(b"ize") {
            return;
        }
        self.set_len(self.j + 1);
        self.k = self.j;
        if self.lookup() {
            return;
        }
        self.write(b'i');
        if self.double_c(self.j) {
            self.set_len(self.j);
            self.k = self.j - 1;
            if self.lookup() {
                return;
            }
            self.write(self.ch(self.j - 1));
        }
        self.set_len(self.j + 1);
        self.write(b'e');
        self.k = self.j + 1;
        if self.lookup() {
            return;
        }
        self.set_len(self.j + 1);
        self.append("ize");
        self.k = old_k;
    }

    fn ncy_endings(&mut self) {
        if !self.ends(b"ncy") {
            return;
        }
        let c = self.ch(self.j);
        if c != b'e' && c != b'a' {
            return;
        }
        self.set(self.j + 2, b't');
        self.set_len(self.j + 3);
        self.k = self.j + 2;
        if self.lookup() {
            return;
        }
        self.set(self.j + 2, b'c');
        self.write(b'e');
        self.k = self.j + 3;
        self.lookup();
    }

    fn ble_endings(&mut self) {
        let old_k = self.k;
        if !self.ends(b"ble") {
            return;
        }
        let c = self.ch(self.j);
        if c != b'a' && c != b'i' {
            return;
        }
        self.set_len(self.j);
        self.k = self.j - 1;
        if self.lookup() {
            return;
        }
        if self.double_c(self.k) {
            self.set_len(self.k);
            self.k -= 1;
            if self.lookup() {
                return;
            }
            self.k += 1;
            self.write(self.ch(self.k - 1));
        }
        self.set_len(self.j);
        self.write(b'e');
        self.k = self.j;
        if self.lookup() {
            return;
        }
        self.set_len(self.j);
        self.append("ate");
        self.k = self.j + 2;
        if self.lookup() {
            return;
        }
        self.set_len(self.j);
        self.write(c);
        self.append("ble");
        self.k = old_k;
    }

    fn ic_endings(&mut self) {
        if !self.ends(b"ic") {
            return;
        }
        self.set_len(self.j + 3);
        self.append("al");
        self.k = self.j + 4;
        if self.lookup() {
            return;
        }
        self.set(self.j + 1, b'y');
        self.set_len(self.j + 2);
        self.k = self.j + 1;
        if self.lookup() {
            return;
        }
        self.set(self.j + 1, b'e');
        if self.lookup() {
            return;
        }
        self.set_len(self.j + 1);
        self.k = self.j;
        if self.lookup() {
            return;
        }
        self.append("ic");
        self.k = self.j + 2;
    }

    fn ion_endings(&mut self) {
        let old_k = self.k;
        if !self.ends(b"ion") {
            return;
        }
        if self.ends_in_word(b"ization") {
            self.set_len(self.j + 3);
            self.write(b'e');
            self.k = self.j + 3;
            self.lookup();
            return;
        }
        if self.ends_in_word(b"ition") {
            self.set_len(self.j + 1);
            self.write(b'e');
            self.k = self.j + 1;
            if self.lookup() {
                return;
            }
            self.set_len(self.j + 1);
            self.append("ition");
            self.k = old_k;
        } else if self.ends_in_word(b"ation") {
            self.set_len(self.j + 3);
            self.write(b'e');
            self.k = self.j + 3;
            if self.lookup() {
                return;
            }
            self.set_len(self.j + 1);
            self.write(b'e');
            self.k = self.j + 1;
            if self.lookup() {
                return;
            }
            self.set_len(self.j + 1);
            self.k = self.j;
            if self.lookup() {
                return;
            }
            self.set_len(self.j + 1);
            self.append("ation");
            self.k = old_k;
        }
        if self.ends_in_word(b"ication") {
            self.set_len(self.j + 1);
            self.write(b'y');
            self.k = self.j + 1;
            if self.lookup() {
                return;
            }
            self.set_len(self.j + 1);
            self.append("ication");
            self.k = old_k;
        }
        self.j = self.k - 3;
        self.set_len(self.j + 1);
        self.write(b'e');
        self.k = self.j + 1;
        if self.lookup() {
            return;
        }
        self.set_len(self.j + 1);
        self.k = self.j;
        if self.lookup() {
            return;
        }
        self.set_len(self.j + 1);
        self.append("ion");
        self.k = old_k;
    }

    fn er_and_or_endings(&mut self) {
        let old_k = self.k;
        if self.ch(self.k) != b'r' {
            return;
        }
        if self.ends(b"izer") {
            self.set_len(self.j + 4);
            self.k = self.j + 3;
            self.lookup();
            return;
        }
        if !(self.ends(b"er") || self.ends(b"or")) {
            return;
        }
        let vowel = self.ch(self.j + 1);
        if self.double_c(self.j) {
            self.set_len(self.j);
            self.k = self.j - 1;
            if self.lookup() {
                return;
            }
            self.write(self.ch(self.j - 1));
        }
        if self.ch(self.j) == b'i' {
            self.set(self.j, b'y');
            self.set_len(self.j + 1);
            self.k = self.j;
            if self.lookup() {
                return;
            }
            self.set(self.j, b'i');
            self.write(b'e');
        }
        if self.ch(self.j) == b'e' {
            self.set_len(self.j);
            self.k = self.j - 1;
            if self.lookup() {
                return;
            }
            self.write(b'e');
        }
        self.set_len(self.j + 2);
        self.k = self.j + 1;
        if self.lookup() {
            return;
        }
        self.set_len(self.j + 1);
        self.k = self.j;
        if self.lookup() {
            return;
        }
        self.write(b'e');
        self.k = self.j + 1;
        if self.lookup() {
            return;
        }
        self.set_len(self.j + 1);
        self.write(vowel);
        self.write(b'r');
        self.k = old_k;
    }

    fn ly_endings(&mut self) {
        let old_k = self.k;
        if !self.ends(b"ly") {
            return;
        }
        self.set(self.j + 2, b'e');
        if self.lookup() {
            return;
        }
        self.set(self.j + 2, b'y');
        self.set_len(self.j + 1);
        self.k = self.j;
        if self.lookup() {
            return;
        }
        if self.j > 0 && self.ch(self.j - 1) == b'a' && self.ch(self.j) == b'l' {
            return;
        }
        self.append("ly");
        self.k = old_k;
        if self.j > 0 && self.ch(self.j - 1) == b'a' && self.ch(self.j) == b'b' {
            self.set(self.j + 2, b'e');
            self.k = self.j + 2;
            return;
        }
        if self.ch(self.j) == b'i' {
            self.set_len(self.j);
            self.write(b'y');
            self.k = self.j;
            if self.lookup() {
                return;
            }
            self.set_len(self.j);
            self.append("ily");
            self.k = old_k;
        }
        self.set_len(self.j + 1);
        self.k = self.j;
    }

    fn al_endings(&mut self) {
        let old_k = self.k;
        if self.len < 4 || !self.ends(b"al") {
            return;
        }
        self.set_len(self.j + 1);
        self.k = self.j;
        if self.lookup() {
            return;
        }
        if self.double_c(self.j) {
            self.set_len(self.j);
            self.k = self.j - 1;
            if self.lookup() {
                return;
            }
            self.write(self.ch(self.j - 1));
        }
        self.set_len(self.j + 1);
        self.write(b'e');
        self.k = self.j + 1;
        if self.lookup() {
            return;
        }
        self.set_len(self.j + 1);
        self.append("um");
        self.k = self.j + 2;
        if self.lookup() {
            return;
        }
        self.set_len(self.j + 1);
        self.append("al");
        self.k = old_k;
        if self.j > 0 && self.ch(self.j - 1) == b'i' && self.ch(self.j) == b'c' {
            self.set_len(self.j - 1);
            self.k = self.j - 2;
            if self.lookup() {
                return;
            }
            self.set_len(self.j - 1);
            self.write(b'y');
            self.k = self.j - 1;
            if self.lookup() {
                return;
            }
            self.set_len(self.j - 1);
            self.append("ic");
            self.k = self.j;
            self.lookup();
            return;
        }
        if self.ch(self.j) == b'i' {
            self.set_len(self.j);
            self.k = self.j - 1;
            if self.lookup() {
                return;
            }
            self.append("ial");
            self.k = old_k;
            self.lookup();
        }
    }

    fn ive_endings(&mut self) {
        let old_k = self.k;
        if !self.ends(b"ive") {
            return;
        }
        self.set_len(self.j + 1);
        self.k = self.j;
        if self.lookup() {
            return;
        }
        self.write(b'e');
        self.k = self.j + 1;
        if self.lookup() {
            return;
        }
        self.set_len(self.j + 1);
        self.append("ive");
        if self.j > 0 && self.ch(self.j - 1) == b'a' && self.ch(self.j) == b't' {
            self.set(self.j - 1, b'e');
            self.set_len(self.j);
            self.k = self.j - 1;
            if self.lookup() {
                return;
            }
            self.set_len(self.j - 1);
            if self.lookup() {
                return;
            }
            self.append("ative");
            self.k = old_k;
        }
        self.set(self.j + 2, b'o');
        self.set(self.j + 3, b'n');
        if self.lookup() {
            return;
        }
        self.set(self.j + 2, b'v');
        self.set(self.j + 3, b'e');
        self.k = old_k;
    }
}

#[cfg(test)]
mod tests {
    use super::kstem;

    #[test]
    fn a_word_stems_as_lucene_kstem_stems_it() {
        // Given rows of the KStem vocabulary test of Lucene for each suffix rule and word list,
        // where the last row of each rule is a dictionary word that stays as it is
        let rows = [
            ("indignities", "indignity"),
            ("copies", "copy"),
            ("ladies", "ladies"),
            ("bosses", "boss"),
            ("excesses", "excesses"),
            ("pages", "page"),
            ("auspices", "auspices"),
            ("traders", "trader"),
            ("lots", "lot"),
            ("buried", "bury"),
            ("married", "married"),
            ("prohibited", "prohibit"),
            ("bored", "bore"),
            ("learned", "learned"),
            ("carrying", "carry"),
            ("rounding", "round"),
            ("showing", "showing"),
            ("accountability", "accountable"),
            ("commodity", "commodity"),
            ("heaviness", "heavy"),
            ("willingness", "willing"),
            ("ratification", "ratify"),
            ("elimination", "eliminate"),
            ("injunction", "injunction"),
            ("cheaper", "cheap"),
            ("larger", "large"),
            ("better", "better"),
            ("liberator", "liberate"),
            ("monitor", "monitor"),
            ("constantly", "constant"),
            ("privately", "private"),
            ("definitely", "definitely"),
            ("political", "politics"),
            ("fanatical", "fanatic"),
            ("practical", "practical"),
            ("federative", "federate"),
            ("competitive", "competitive"),
            ("infringement", "infringe"),
            ("disappointment", "disappointment"),
            ("redeemable", "redeem"),
            ("deductible", "deduct"),
            ("memorable", "memorable"),
            ("landlordism", "landlord"),
            ("federalism", "federalism"),
            ("stenographic", "stenography"),
            ("traffic", "traffic"),
            ("insurgency", "insurgent"),
            ("sufficiency", "sufficiency"),
            ("reappearance", "reappear"),
            ("issuance", "issue"),
            ("ordinance", "ordinance"),
            ("going", "go"),
            ("dying", "die"),
            ("used", "use"),
            ("severely", "severe"),
            ("americans", "america"),
            ("canadian", "canada"),
            ("children", "children"),
            ("is", "is"),
        ];

        // Then each word gets the stem of the Lucene row
        for (word, stem) in rows {
            assert_eq!(kstem(word), stem, "{word}");
        }
    }

    #[test]
    fn a_word_out_of_the_length_or_letter_range_stays_as_it_is() {
        // Given the guards of KStemmer.stem in Lucene: a word of fewer than 3 or more than 49
        // characters, or with a character outside a to z, is not stemmed
        let longest = format!("{}s", "x".repeat(48));
        let too_long = format!("{}s", "x".repeat(49));

        // Then only the words inside the guards lose their plural s
        assert_eq!(kstem(&longest), "x".repeat(48));
        assert_eq!(kstem(&too_long), too_long);
        assert_eq!(kstem("pages2"), "pages2");
        assert_eq!(kstem("Pages"), "Pages");
        assert_eq!(kstem("pagés"), "pagés");
    }
}
