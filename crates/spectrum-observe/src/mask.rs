//! Masking of secrets in text before it is sent to a provider. See
//! docs/phase2-canvas-design.md, "Observation and privacy".
//!
//! Rules run in order on the text as masked so far:
//! - known key formats;
//! - values after a secret-looking label;
//! - seed (recovery) phrases: lowercase word runs after a seed label, numbered word
//!   grids, and whole lines of twelve or more short lowercase words;
//! - long high-entropy strings, except shapes that are rarely secrets on their own
//!   (UUIDs, plain hex digests, `sha256-`/`sha384-`/`sha512-` integrity strings and
//!   word-like letter runs). A labelled value is masked by the label rules first,
//!   whatever its shape.
//!
//! A masked span becomes `[masked: KIND, N chars]`. The original is returned to the
//! caller for the person's local review and is never sent.
//!
//! This is a second line of defence: it cannot catch a passphrase of ordinary words,
//! or a key that OCR misread past every pattern.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::{Captures, Regex};

/// One masked span: which rule masked it, and what it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mask {
    pub rule: &'static str,
    pub original: String,
}

struct Rule {
    kind: &'static str,
    pattern: Regex,
    /// The capture group to mask (0: the whole match).
    group: usize,
    /// A further check on the masked part; a match it refuses stays as it is.
    accept: Option<fn(&str) -> bool>,
    /// A further check on the masked part and the rest of the match after it.
    after: Option<fn(&str, &str) -> bool>,
}

fn rule(kind: &'static str, pattern: &str, group: usize) -> Rule {
    Rule {
        kind,
        pattern: Regex::new(pattern).expect("a valid masking pattern"),
        group,
        accept: None,
        after: None,
    }
}

fn checked_rule(kind: &'static str, pattern: &str, group: usize, accept: fn(&str) -> bool) -> Rule {
    Rule {
        accept: Some(accept),
        ..rule(kind, pattern, group)
    }
}

/// What a generic high-entropy match of a benign shape is recorded as by
/// [`mask_for_painting`]. [`mask`] leaves such text as it is.
pub const BENIGN_HIGH_ENTROPY: &str = "benign high entropy";

/// Korean labels. OCR, notably the Windows Korean engine, returns Hangul with a
/// space between syllables (`비 밀 번 호`), so whitespace between syllables is allowed.
/// Windows OCR also reads the `밀` of `비밀번호` as `일`. `키` (key) counts only after
/// API, 인증 (authentication), 비밀 (secret) or 개인 (private).
macro_rules! korean_labels {
    () => {
        r"비\s*[밀일]\s*번\s*호|암\s*호|(?:인\s*증|비\s*밀|개\s*인|[Aa][Pp][Ii])[ \t]*키|토\s*큰"
    };
}
const KOREAN_LABELS: &str = korean_labels!();

/// Words that mark what stands beside them as a secret.
const LABELS: &str = concat!(
    r"password|passwd|pwd|secret|token|api[ _-]?key|access[ _-]?key|",
    korean_labels!()
);

static LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("(?i)(?:{LABELS})")).expect("a valid pattern"));

/// Words beside `PWD` that make it the working directory, a path, not a password
/// (`프로젝트 PWD`, `Working dir (PWD)`).
static DIRECTORY_HINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)path|dir|folder|working|cwd|project|workspace|location|경\s*로|폴\s*더|디\s*렉|프\s*로\s*젝\s*트|작\s*업|위\s*치",
    )
    .expect("a valid pattern")
});

/// Whether a field called `name` holds a secret. `PWD` counts, except beside a word
/// for a directory, path, project or workspace: there it is the working directory.
pub fn is_secret_label(name: &str) -> bool {
    LABEL
        .find_iter(name)
        .any(|label| !label.as_str().eq_ignore_ascii_case("pwd") || !DIRECTORY_HINT.is_match(name))
}

/// A filesystem path: rooted at a drive (`C:\`), `/`, `\`, `~/` or `./`, with at least
/// two separators, and every part made of word-like letter runs, digits and `-_. `.
/// A labelled value of this shape is a location (`PWD=/home/dev/app`), not a secret.
/// Random parts stay masked: each part must pass the same word-like test as benign
/// high-entropy text.
fn looks_like_path(value: &str) -> bool {
    static ROOT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:[A-Za-z]:[\\/]|~[\\/]|\.{1,2}[\\/]|[\\/])").expect("a valid pattern")
    });
    static PART: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9 ._-]+$").expect("a valid pattern"));
    if !ROOT.is_match(value) || value.matches(['/', '\\']).count() < 2 {
        return false;
    }
    let path = value
        .get(2..)
        .filter(|_| value.as_bytes().get(1) == Some(&b':'));
    path.unwrap_or(value)
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != "~" && *part != "." && *part != "..")
        .all(|part| {
            PART.is_match(part)
                && !CAPITALS_BY_DIGIT.is_match(part)
                && LETTER_RUN
                    .find_iter(part)
                    .all(|run| WORDLIKE_RUN.is_match(run.as_str()))
        })
}

/// A labelled value is masked unless it is a filesystem path.
fn not_a_path(value: &str) -> bool {
    !looks_like_path(value)
}

/// Whether `s` is one plain word: letters only, word-like (`Spectrum`, `refresh`,
/// `QA`). A random token is rarely all letters in one case pattern.
fn is_plain_word(s: &str) -> bool {
    s.len() >= 2 && s.bytes().all(|b| b.is_ascii_alphabetic()) && WORDLIKE_RUN.is_match(s)
}

/// A value read without a separator after a Korean label is a secret unless it is a
/// plain word with more Korean after it: then it is part of a phrase.
fn not_a_word_in_a_korean_phrase(value: &str, after: &str) -> bool {
    !(is_plain_word(value)
        && after
            .trim_start()
            .starts_with(|c: char| ('가'..='힣').contains(&c)))
}

/// What replaces the value of a field whose label says it is a secret.
pub fn labelled(original: &str) -> String {
    marker("labelled secret", original)
}

/// What replaces a further line of a private key block.
pub fn private_key_line(original: &str) -> String {
    marker("private key", original)
}

static PRIVATE_KEY_BEGIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----").expect("a valid PEM begin marker")
});
static PRIVATE_KEY_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----END [A-Z ]*PRIVATE KEY-----").expect("a valid PEM end marker")
});

/// Whether an OCR reading contains a recognizable private-key block marker.
pub fn contains_private_key_begin(text: &str) -> bool {
    PRIVATE_KEY_BEGIN.is_match(text)
}

/// Whether an OCR reading contains a matching-form private-key end marker.
pub fn contains_private_key_end(text: &str) -> bool {
    PRIVATE_KEY_END.is_match(text)
}

/// The recognized PEM marker sequence without any surrounding reading content.
pub(crate) fn private_key_markers_only(text: &str) -> Option<String> {
    let mut markers: Vec<(usize, &str)> = PRIVATE_KEY_BEGIN
        .find_iter(text)
        .map(|found| (found.start(), found.as_str()))
        .chain(
            PRIVATE_KEY_END
                .find_iter(text)
                .map(|found| (found.start(), found.as_str())),
        )
        .collect();
    markers.sort_by_key(|(at, _)| *at);
    (!markers.is_empty()).then(|| {
        markers
            .into_iter()
            .map(|(_, marker)| marker)
            .collect::<Vec<_>>()
            .join(" ")
    })
}

/// Whether any reading contains a private-key begin marker, and the most
/// conservative remaining depth after applying each reading's markers in order.
pub(crate) fn private_key_line_state<'a>(
    depth: usize,
    readings: impl IntoIterator<Item = &'a str>,
) -> (bool, usize) {
    let mut begins = false;
    let mut next_depth = None;
    for reading in readings {
        let mut events: Vec<(usize, bool)> = PRIVATE_KEY_BEGIN
            .find_iter(reading)
            .map(|found| (found.start(), true))
            .chain(
                PRIVATE_KEY_END
                    .find_iter(reading)
                    .map(|found| (found.start(), false)),
            )
            .collect();
        events.sort_by_key(|(at, _)| *at);
        let mut candidate = depth;
        for &(_, is_begin) in &events {
            begins |= is_begin;
            candidate = if is_begin {
                candidate.saturating_add(1)
            } else {
                candidate.saturating_sub(1)
            };
        }
        next_depth = Some(next_depth.map_or(candidate, |previous: usize| previous.max(candidate)));
    }
    (begins, next_depth.unwrap_or(depth))
}

static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    vec![
        rule(
            "private key",
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----(?s:.*?)(?:-----END [A-Z ]*PRIVATE KEY-----|\z)",
            0,
        ),
        rule(
            "jwt",
            r"\beyJ[A-Za-z0-9_-]{5,}\.eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}",
            0,
        ),
        rule("api key", r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}", 0),
        rule(
            "github token",
            r"\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{40,})",
            0,
        ),
        rule("aws key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", 0),
        rule("slack token", r"\bxox[abposr]-[A-Za-z0-9-]{10,}", 0),
        rule("google key", r"\bAIza[0-9A-Za-z_-]{35}", 0),
        rule("url password", r"://[^\s:/@\[]+:([^\s@/\[]+)@", 1),
        // OCR misreads the `@` (`€`, `©`) or drops it. After `scheme://user:`, a value
        // that is not only digits (a port) is masked up to the next `/`, `@` or space,
        // host included: fail closed.
        rule(
            "url password",
            r"://[^\s:/@\[]+:([^\s/@\[]*[^\d\s/@\[][^\s/@\[]*)",
            1,
        ),
        // OCR also reads the separating `:` as `;` or `•`. An identifier that ends in
        // `_key`, `-key` or `.key` (`STRIPE_SECRET_KEY=`, `"private_key":`) is a label
        // too. A filesystem path after a label is a location, not a secret
        // (`PWD=/home/dev/app`, `TOKEN_FILE=C:\keys\app.txt`).
        checked_rule(
            "labelled secret",
            &format!(
                r#"(?i)(?:{LABELS}|[a-z0-9]+[_.-]key)["']?\s*[:=;•：]\s*["']?([^\s"',;\[][^\s"',;]*)"#
            ),
            1,
            not_a_path,
        ),
        // Env-style names in capitals with a segment that starts with PASS, PWD,
        // SECRET, TOKEN or KEY, allowing up to four more letters for OCR misreads and
        // plurals (`DB_PASSNORD=`, `AWS_ACCESS_KEY_IO=`, a lone `KEY=`). Case matters:
        // `"key": "name"` stays readable.
        checked_rule(
            "labelled secret",
            r#"\b(?:[A-Z0-9]+[_.-])*(?:PASS|PWD|SECRET|TOKEN|KEY)[A-Z]{0,4}(?:[_.-][A-Z0-9]+)*["']?\s*[:=;•：]\s*["']?([^\s"',;\[][^\s"',;]*)"#,
            1,
            not_a_path,
        ),
        // A bare `key` label is common in ordinary data (`"key": "name"`), so only a
        // long key-shaped value after it counts.
        rule(
            "labelled secret",
            r#"(?i)\bkey["']?\s*[:=;•]\s*["']?([0-9a-f]{32,}|[A-Za-z0-9+/_-]{32,}={0,2})(?:[^A-Za-z0-9+/_=-]|$)"#,
            1,
        ),
        // A Korean label followed by up to two more words before the separator
        // (`비밀번호 확인:`). Only a value of printable ASCII counts.
        checked_rule(
            "labelled secret",
            &format!(
                r#"(?:{KOREAN_LABELS})(?:[ \t]+[가-힣]{{1,4}}){{1,2}}[ \t]*[:=;•：][ \t]*["']?([A-Za-z0-9][!-~]*)"#
            ),
            1,
            not_a_path,
        ),
        // OCR can drop the separator, leaving the value directly after a Korean label
        // or after a space. Only a whole run of printable ASCII starting with a Latin
        // letter or digit counts, so Korean words after a label stay readable. A plain
        // word with more Korean after it is part of a phrase, such as a todo title
        // (`토큰 refresh 버그`), not a value.
        Rule {
            after: Some(not_a_word_in_a_korean_phrase),
            ..checked_rule(
                "labelled secret",
                &format!(r#"(?:{KOREAN_LABELS})[ \t]*([A-Za-z0-9][!-~]*)(?:[ \t]+[가-힣]|\s|$)"#),
                1,
                not_a_path,
            )
        },
        // Seed (recovery) phrases. BIP-39 words are 3 to 8 lowercase letters; a phrase
        // is 12 to 24 of them, sometimes numbered. After a seed label, six or more such
        // words in a row are masked, so a phrase wrapped over lines is still caught.
        checked_rule(
            "seed phrase",
            &format!(
                r#"(?:{SEED_LABELS})["']?\s*[:=;•：]?\s*["']?((?:{SEED_WORD})(?:\s+(?:{SEED_WORD})){{5,}})"#
            ),
            1,
            few_stopwords,
        ),
        // Numbered words in a grid, two or more on a line (`1. amber  2. basket`).
        rule(
            "seed phrase",
            r"(?:^|\s)(\d{1,2}\s*[.)]\s*[a-z]{3,8}(?:\s+\d{1,2}\s*[.)]\s*[a-z]{3,8})+)(?:\s|$)",
            1,
        ),
        // A whole line of twelve or more such words with hardly any common English
        // words: a phrase written out without a label.
        checked_rule(
            "seed phrase",
            &format!(r"(?m)^[ \t]*((?:{SEED_WORD})(?:[ \t]+(?:{SEED_WORD})){{11,}})[ \t]*$"),
            1,
            few_stopwords,
        ),
    ]
});

/// Labels that introduce a seed (recovery) phrase, in English and Korean.
const SEED_LABELS: &str = concat!(
    r"(?i:\b(?:(?:secret\s+)?recovery\s+(?:phrase|words?)|seed(?:\s+(?:phrase|words?))?|",
    r"mnemonic(?:\s+(?:phrase|words?))?|backup\s+phrase))|",
    r"시\s*드(?:\s*(?:구\s*문|문\s*구))?|복\s*구\s*(?:구\s*문|문\s*구)|니\s*모\s*닉"
);

/// One word of a seed phrase, optionally numbered (`7. walnut`).
const SEED_WORD: &str = r"(?:\d{1,2}\s*[.)]\s*)?[a-z]{3,8}";

/// Common English words that are rare in a seed phrase but frequent in prose.
const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "your", "you", "are", "was", "were",
    "near", "over", "into", "will", "not", "have", "has", "its", "our", "but", "can", "these",
    "those", "then", "than", "when", "which", "what", "there", "their", "they", "them", "been",
    "used", "use", "using", "each", "should", "would", "could", "must", "may", "here", "how",
    "who", "where", "does", "did", "is", "it", "of", "to", "in", "on", "be", "or", "an",
];

/// Whether a run of words has fewer than two common English words: prose rarely does.
fn few_stopwords(run: &str) -> bool {
    run.split(|c: char| !c.is_ascii_lowercase())
        .filter(|word| STOPWORDS.contains(word))
        .count()
        < 2
}

static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
        .expect("a valid UUID pattern")
});
static HEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-fA-F]+$").expect("a valid hex pattern"));
static INTEGRITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^sha(?:256|384|512)-[A-Za-z0-9+/]+={0,2}$").expect("a valid SRI pattern")
});
static LETTER_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z]+").expect("a valid letter-run pattern"));
static WORDLIKE_RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[A-Z]+|[A-Z]?[a-z]+(?:[A-Z][a-z]{2,})*)$").expect("a valid word-run pattern")
});
static CAPITALS_BY_DIGIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Z]{2,}[0-9]|[0-9][A-Z]{2,}").expect("a valid capitals pattern")
});

/// Whether a generic high-entropy match has a shape that is rarely a secret on its
/// own: a UUID, a plain hex digest (commit, `sha256sum`, `@sha256:` image digest), a
/// Subresource Integrity hash (`sha512-…`), or word-like text, where every letter run
/// is lower case, upper case or capitalized camel case with humps of at least three
/// letters (random tokens mix case inside runs), no run of capitals touches a digit
/// (`AKIAVLLTU7…`), the longest run has at least five letters and runs average at least
/// four, or the text ends in a file extension (`spectrum-v0.4.2-x86_64.zip`).
/// In `NAME=value` only the value is judged, so a word-like name cannot carry a random
/// value through. PR #127 measured that the word-like test exempted about 1.5% of random
/// 20-character tokens before the hump and capitals limits were added. Hex keys and
/// such tokens stay masked when a label marks them.
fn benign_shape(s: &str) -> bool {
    if UUID.is_match(s) || HEX.is_match(s) || INTEGRITY.is_match(s) {
        return true;
    }
    if let Some((_, value)) = s.trim_end_matches('=').split_once('=') {
        return benign_shape(value);
    }
    if is_stamped_identifier(s) || is_member_path(s) {
        return true;
    }
    if CAPITALS_BY_DIGIT.is_match(s) {
        return false;
    }
    let runs: Vec<usize> = LETTER_RUN.find_iter(s).map(|m| m.len()).collect();
    !runs.is_empty()
        && LETTER_RUN
            .find_iter(s)
            .all(|m| WORDLIKE_RUN.is_match(m.as_str()))
        && runs.iter().copied().max().unwrap_or(0) >= 5
        && (runs.iter().sum::<usize>() >= 4 * runs.len() || FILE_EXTENSION.is_match(s))
}

/// An identifier built from words, numbers and timestamps, such as a todo, run or
/// branch name (`qa_fix_overmask_20261210T1530`, `QA_RUN_20261210_153045`,
/// `run-20261210-153045-ab12cd`): two or more parts split by `_ - . / :`, at least one
/// a plain word of three or more letters, the others plain words, numbers, compact
/// timestamps (`20261210T1530`) or at most one short lowercase id of letters and digits
/// (`d59509`). Random tokens mix case or digits inside their parts.
fn is_stamped_identifier(s: &str) -> bool {
    static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[0-9]{1,8}T[0-9]{1,6}Z?$").expect("a valid timestamp pattern")
    });
    static SHORT_ID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-z0-9]{1,8}$").expect("a valid id pattern"));
    let parts: Vec<&str> = s
        .split(['_', '-', '.', '/', ':'])
        .filter(|part| !part.is_empty())
        .collect();
    let mut short_ids = 0;
    let mut word = false;
    for part in &parts {
        if is_plain_word(part) || (part.len() == 1 && part.bytes().all(|b| b.is_ascii_alphabetic()))
        {
            word |= part.len() >= 3;
        } else if !part.bytes().all(|b| b.is_ascii_digit()) && !TIMESTAMP.is_match(part) {
            if !SHORT_ID.is_match(part) {
                return false;
            }
            short_ids += 1;
        }
    }
    parts.len() >= 2 && word && short_ids <= 1
}

/// Code that names a member (`document.getElementById`, `event.preventDefault`): two or
/// more dot-separated names of letters in camel case, with a word of five letters or more
/// and humps averaging three. Its short humps (`By`, `Id`) keep it from the word-like
/// test; random tokens have digits, or humps of one or two letters.
fn is_member_path(s: &str) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:[a-z]+|[A-Z][a-z]+)(?:[A-Z][a-z]+)*$").expect("a valid name pattern")
    });
    static HUMP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[A-Z]?[a-z]+").expect("a valid hump pattern"));
    let s = s.trim_end_matches('.');
    if !s.contains('.') || !s.split('.').all(|part| NAME.is_match(part)) {
        return false;
    }
    let humps: Vec<usize> = HUMP.find_iter(s).map(|m| m.len()).collect();
    humps.iter().any(|&n| n >= 5) && humps.iter().sum::<usize>() >= 3 * humps.len()
}

/// Whether `s`, one word as OCR split a line, is ordinary rather than a piece of a
/// split token: a plain word (`Spectrum`, `QA`), a number, a date or time
/// (`2026-12-10`, `15:30`, `2026-12-10_1530`) or punctuation alone (`·`, `/`).
pub(crate) fn is_ordinary_word(s: &str) -> bool {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[0-9]{1,8}(?:[-/.:_][0-9]{1,8})*$").expect("a valid date pattern")
    });
    is_plain_word(s) || NUMBER.is_match(s) || !s.chars().any(char::is_alphanumeric)
}

static FILE_EXTENSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.[a-z][a-z0-9]{1,3}$").expect("a valid extension pattern"));

static CANDIDATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/=_.\-]{20,}").expect("a valid pattern"));

fn marker(kind: &str, original: &str) -> String {
    format!("[masked: {kind}, {} chars]", original.chars().count())
}

/// Shannon entropy in bits per character.
fn entropy(s: &str) -> f64 {
    let mut counts = std::collections::HashMap::new();
    for c in s.chars() {
        *counts.entry(c).or_insert(0u32) += 1;
    }
    let n = s.chars().count() as f64;
    counts
        .values()
        .map(|&k| {
            let p = f64::from(k) / n;
            -p * p.log2()
        })
        .sum()
}

/// Looks random: at least three of lower case, upper case, digits and symbols, and
/// high entropy.
fn looks_random(s: &str) -> bool {
    let classes = [
        s.chars().any(|c| c.is_ascii_lowercase()),
        s.chars().any(|c| c.is_ascii_uppercase()),
        s.chars().any(|c| c.is_ascii_digit()),
        s.chars().any(|c| !c.is_ascii_alphanumeric()),
    ];
    classes.iter().filter(|&&c| c).count() >= 3 && entropy(s) >= 3.5
}

fn transform(
    text: &str,
    keep_benign: bool,
    mut replacement: impl FnMut(&str, &str) -> String,
    mut record: impl FnMut(&'static str, &str),
) -> String {
    let mut current = text.to_owned();
    for r in RULES.iter() {
        current = r
            .pattern
            .replace_all(&current, |c: &Captures| {
                let whole = c.get(0).expect("the whole match");
                let Some(part) = c.get(r.group) else {
                    return whole.as_str().to_owned();
                };
                if r.accept.is_some_and(|accept| !accept(part.as_str()))
                    || r.after.is_some_and(|after| {
                        !after(part.as_str(), &whole.as_str()[part.end() - whole.start()..])
                    })
                {
                    return whole.as_str().to_owned();
                }
                record(r.kind, part.as_str());
                let (start, end) = (part.start() - whole.start(), part.end() - whole.start());
                let w = whole.as_str();
                format!(
                    "{}{}{}",
                    &w[..start],
                    replacement(r.kind, part.as_str()),
                    &w[end..]
                )
            })
            .into_owned();
    }
    current = CANDIDATE
        .replace_all(&current, |c: &Captures| {
            let s = c.get(0).expect("the whole match").as_str();
            if !looks_random(s) {
                s.to_owned()
            } else if !benign_shape(s) {
                record("high entropy", s);
                replacement("high entropy", s)
            } else if keep_benign {
                record(BENIGN_HIGH_ENTROPY, s);
                replacement(BENIGN_HIGH_ENTROPY, s)
            } else {
                s.to_owned()
            }
        })
        .into_owned();
    current
}

/// Masks `text`. Returns the masked text and what was masked, in order of the rules.
pub fn mask(text: &str) -> (String, Vec<Mask>) {
    let mut masks = Vec::new();
    let current = transform(text, false, marker, |rule, original| {
        masks.push(Mask {
            rule,
            original: original.to_owned(),
        });
    });
    (current, masks)
}

/// Like [`mask`], also recording generic high-entropy matches of a benign shape as
/// [`BENIGN_HIGH_ENTROPY`], so painting can still cover them where another reading of
/// the same place found a secret.
pub(crate) fn mask_for_painting(text: &str) -> Vec<Mask> {
    let mut masks = Vec::new();
    transform(text, true, marker, |rule, original| {
        masks.push(Mask {
            rule,
            original: original.to_owned(),
        });
    });
    masks
}

/// Returns only the searchable source portions after applying the same rules and
/// visible-text length limit. Generated mask markers are separators, never evidence.
pub(crate) fn searchable_segments(text: &str, max_chars: usize) -> Vec<String> {
    let present: HashSet<char> = text.chars().collect();
    let separator = (0..=0x10ffff)
        .filter_map(char::from_u32)
        .find(|character| !present.contains(character))
        .expect("bounded text cannot contain every Unicode scalar value");
    let transformed = transform(
        text,
        false,
        |kind, original| {
            let marker_chars = marker(kind, original).chars().count();
            let mut placeholder = String::with_capacity(marker_chars);
            placeholder.push('[');
            for _ in 2..marker_chars {
                placeholder.push(separator);
            }
            placeholder.push(']');
            placeholder
        },
        |_, _| {},
    );
    let chars: Vec<char> = transformed.chars().collect();
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut index = 0;
    let mut rendered_chars = 0;
    while index < chars.len() && rendered_chars < max_chars {
        if chars[index] == '[' && chars.get(index + 1) == Some(&separator) {
            let start = index;
            index += 2;
            while chars.get(index) == Some(&separator) {
                index += 1;
            }
            if chars.get(index) == Some(&']') {
                index += 1;
            }
            let marker_chars = index - start;
            if rendered_chars + marker_chars > max_chars {
                break;
            }
            segments.push(std::mem::take(&mut current));
            rendered_chars += marker_chars;
        } else {
            current.push(chars[index]);
            index += 1;
            rendered_chars += 1;
        }
    }
    segments.push(current);
    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masked(text: &str) -> String {
        mask(text).0
    }

    fn rules(text: &str) -> Vec<&'static str> {
        mask(text).1.iter().map(|m| m.rule).collect()
    }

    #[test]
    fn known_formats_are_masked() {
        let openai = "sk-proj-AbCdEfGhIjKlMnOpQrStUvWx1234";
        let (out, masks) = mask(&format!("my key is {openai} ok"));
        assert_eq!(out, "my key is [masked: api key, 36 chars] ok");
        assert_eq!(
            masks,
            [Mask {
                rule: "api key",
                original: openai.into()
            }]
        );

        for (text, rule) in [
            ("sk-ant-api03-abcdefghijklmnopqrstuvwxyz", "api key"),
            ("ghp_abcdefghijklmnopqrstuvwxyz0123456789", "github token"),
            (
                "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
                "github token",
            ),
            ("AKIAIOSFODNN7EXAMPLE", "aws key"),
            ("xoxb-1234567890-abcdefghij", "slack token"),
            ("AIzaSyA1234567890abcdefghijklmnopqrstuv", "google key"),
            (
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.abcdefSIGNATURE",
                "jwt",
            ),
        ] {
            assert_eq!(rules(text), [rule], "{text}");
            assert!(!masked(text).contains(&text[4..12]), "{text}");
        }
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEow\nabc\n-----END RSA PRIVATE KEY-----";
        assert_eq!(
            masked(&format!("x\n{pem}\ny")),
            "x\n[masked: private key, 72 chars]\ny"
        );
        assert_eq!(
            masked("postgres://admin:hunter2@db:5432/app"),
            "postgres://admin:[masked: url password, 7 chars]@db:5432/app"
        );
    }

    #[test]
    fn labelled_values_are_masked() {
        assert_eq!(
            masked("password: hunter2"),
            "password: [masked: labelled secret, 7 chars]"
        );
        assert_eq!(
            masked("API_KEY=abc123"),
            "API_KEY=[masked: labelled secret, 6 chars]"
        );
        assert_eq!(
            masked("\"token\": \"t0k\""),
            "\"token\": \"[masked: labelled secret, 3 chars]\""
        );
        assert_eq!(
            masked("비밀번호: 1234"),
            "비밀번호: [masked: labelled secret, 4 chars]"
        );
        // Readings recorded from OCR (docs/measurements/ocr-masking-cost.md): Windows
        // OCR spaces Hangul syllables, and OCR reads `:` as `;` or drops it.
        for (text, value) in [
            ("비 밀 번 호:d5w86Pif9n92", "d5w86Pif9n92"),
            ("비 밀 번호:5FrRJ6cpBEvi", "5FrRJ6cpBEvi"),
            ("비밀번호;faAc5r3WrJLu", "faAc5r3WrJLu"),
            ("비밀번호MbP6Pg8vx477", "MbP6Pg8vx477"),
            ("비 일 번 호:HtV8bEKq5YFp", "HtV8bEKq5YFp"),
            ("비 일 번호•HfHU4Qj8pajy", "HfHU4Qj8pajy"),
            ("비 일 번호 GUpgzVK6YJNE", "GUpgzVK6YJNE"),
            ("토 큰 = XQmtukcPDxk", "XQmtukcPDxk"),
            ("인 증 키: 12345678", "12345678"),
            ("password;4ZbMBz5QkPUk", "4ZbMBz5QkPUk"),
        ] {
            let (out, masks) = mask(text);
            assert!(!out.contains(value), "{text} -> {out}");
            assert_eq!(
                masks
                    .iter()
                    .map(|m| m.original.as_str())
                    .collect::<Vec<_>>(),
                [value],
                "{text}"
            );
        }
        // A known format beside a label is masked once, by the more specific rule.
        let (out, masks) = mask("OPENAI_API_KEY=sk-abcdefghijklmnopqrstuvwx");
        assert_eq!(out, "OPENAI_API_KEY=[masked: api key, 27 chars]");
        assert_eq!(masks.len(), 1);
    }

    #[test]
    fn random_looking_strings_are_masked() {
        assert_eq!(
            rules("value Zx8k2LmQ9vR4tY7wPa3sDf6G here"),
            ["high entropy"]
        );
        // Random tokens whose letter runs are not word-like stay masked.
        for token in [
            "Ab3dEf6hJk8mNp2qRs4tUv",
            "9fK2-xQ7_pL4mZ8vR1wT6yB3",
            "dGhpcyBpcyBub3QgYSByZWFsIGtleQ==x9",
        ] {
            assert_eq!(rules(token), ["high entropy"], "{token}");
        }
    }

    const HEX40: &str = "3f2a9c41e07b5d86a1c2e3f4a5b6c7d8e9f01234";
    const HEX64: &str = "9b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c";

    #[test]
    fn benign_shapes_are_not_generic_secrets() {
        // Lines from the PR #127 negative scene (docs/measurements/ocr-secret-masking-2026-12-10.md).
        let sri = "sha512-Zx8k2LmQ9vR4tY7wPa3sDf6GhJ1kL0mN9bV8cX7zA6sD5fG4hJ3kL2qW1eR0tY9uI8oP7aS6dF5gH4jK3lZ2xC1vB0nM9qW8==";
        for text in [
            format!("commit {HEX40}"),
            format!("{HEX64}  spectrum-v0.4.2-x86_64.zip"),
            "id = \"123e4567-e89b-42d3-a456-426614174000\"".to_owned(),
            "request_id: 0f8fad5b-d9cb-469f-a165-70867728950e".to_owned(),
            format!("integrity: {sri}"),
            format!("docker pull ghcr.io/example/app@sha256:{HEX64}"),
            "    let token_count = tokens.iter().filter(|t| t.is_word()).count();".to_owned(),
            "    let password_policy = PasswordPolicy::default();".to_owned(),
            "fn main() -> Result<(), Box<dyn std::error::Error>> {".to_owned(),
            "Forgot password? Reset it from the sign-in page.".to_owned(),
            "비밀번호를 잊으셨나요? 로그인 화면에서 재설정하세요.".to_owned(),
            "DATABASE_URL=postgres-replica.internal".to_owned(),
            "Write down your 24-word recovery phrase and keep it offline.".to_owned(),
            "Never share this phrase. Support will never ask for it.".to_owned(),
            "The quick brown fox jumps over the lazy dog near the river bank".to_owned(),
            "the random seed used for every test run across these builds".to_owned(),
            "1. Open the settings page".to_owned(),
            "const $ = id => document.getElementById(id);".to_owned(),
            "window.requestAnimationFrame(tick);".to_owned(),
            "암호화 설정: AES".to_owned(),
            "\"key\": \"name\"".to_owned(),
        ] {
            assert_eq!(mask(&text), (text.clone(), Vec::new()), "{text}");
        }
        // Painting still learns about them, to cover them where a secret was read.
        assert_eq!(
            mask_for_painting("request_id: 0f8fad5b-d9cb-469f-a165-70867728950e")
                .iter()
                .map(|m| m.rule)
                .collect::<Vec<_>>(),
            [BENIGN_HIGH_ENTROPY]
        );
    }

    #[test]
    fn labelled_values_stay_masked_whatever_their_shape() {
        for (text, value) in [
            (format!("SECRET_KEY={HEX64}"), HEX64),
            (format!("api_key: {HEX64}"), HEX64),
            (format!("\"private_key\": \"{HEX64}\""), HEX64),
            (format!("key: {HEX64}"), HEX64),
            (format!("token={HEX40}"), HEX40),
            (
                "password: 123e4567-e89b-42d3-a456-426614174000".to_owned(),
                "123e4567-e89b-42d3-a456-426614174000",
            ),
            (
                "STRIPE_SECRET_KEY=sk_live_Ab3dEf6hJk8mNp2q".to_owned(),
                "sk_live_Ab3dEf6hJk8mNp2q",
            ),
        ] {
            let (out, masks) = mask(&text);
            assert!(!out.contains(value), "{text} -> {out}");
            assert_eq!(masks.len(), 1, "{text}: {masks:?}");
            assert_eq!(masks[0].rule, "labelled secret", "{text}");
        }
        // A PEM block is masked whatever its body looks like.
        assert_eq!(
            rules(&format!(
                "-----BEGIN PRIVATE KEY-----\n{HEX64}\n-----END PRIVATE KEY-----"
            )),
            ["private key"]
        );
    }

    #[test]
    fn misread_env_lines_from_the_pr128_rerun_are_masked() {
        // Windows OCR and PP-OCRv5 readings that PR #128's rules left unmasked
        // (docs/measurements/ocr-secret-masking-2026-12-10.md, "Regressions").
        for (text, secret) in [
            ("DB_PASSNORD=23sBpQe6dssxau", "23sBpQe6dssxau"),
            (
                "AWS ACCESS_KEY_IO=AKIAVLLTU7GVK23P•150T2",
                "AKIAVLLTU7GVK23P",
            ),
            (
                "OATAEASE IJRL=postgres://app:YThqEuegcoseä35P€db.internE1.test:5432/app",
                "YThqEuegcose",
            ),
            (
                "STRIPE_SECRET KEY=sk_1ive—cjHc3z3cS64pZWYRdY:rPnc5dHzipBE",
                "cjHc3z3cS64pZWYRdY",
            ),
        ] {
            let (out, masks) = mask(text);
            assert!(!out.contains(secret), "{text} -> {out}");
            assert!(!masks.is_empty(), "{text}");
        }
    }

    #[test]
    fn word_like_names_cannot_carry_random_values() {
        // The value after `=` is judged alone, camel humps need three letters, and
        // capitals touching a digit are not word-like.
        for text in [
            "NEWRELIC_LICENSE=23sBpQe6dssxauKq",
            "region=AKIAVLLTU7GVK23PXQ",
            "22umbreUa23.Iadder24",
            "-----BE61NOPENSSHPRIVATE",
        ] {
            assert_eq!(rules(text), ["high entropy"], "{text}");
        }
        // Word-like names and values, ports and plain capitals stay readable.
        for text in [
            "DATABASE_URL=postgres-replica.internal",
            "FEATURE_FLAGS=search,export,beta-ui",
            "KEYBOARD_LAYOUT=us",
            "BYPASS_CACHE=true",
            "LOG_LEVEL=debug",
            "http://localhost:3000/api/v1",
            "https://example.com:443/path",
            "getHttpClientBuilderFactory",
            "spectrum-v0.4.2-x86_64.zip",
            "\"key\": \"name\"",
        ] {
            assert_eq!(mask(text), (text.to_owned(), Vec::new()), "{text}");
        }
    }

    #[test]
    fn seed_phrases_are_masked() {
        let phrase =
            "amber basket cactus dolphin engine fabric garden harbor island jacket kettle lemon";
        for text in [
            format!("Recovery phrase: {phrase}"),
            format!("Secret Recovery Phrase {phrase}"),
            format!("seed: {phrase}"),
            format!("mnemonic = \"{phrase}\""),
            format!("시드 구문: {phrase}"),
            format!("복구 구문 {phrase}"),
            phrase.to_owned(),
        ] {
            let (out, masks) = mask(&text);
            assert!(!out.contains("dolphin"), "{text} -> {out}");
            assert!(masks.iter().all(|m| m.rule == "seed phrase"), "{text}");
        }
        // Part of a phrase after a label, wrapped over lines.
        let (out, _) = mask("seed words: walnut yellow zebra anchor bridge candle\ndesert");
        assert!(!out.contains("walnut") && !out.contains("candle"), "{out}");
        // Numbered grid rows, as Windows OCR reads them.
        for row in [
            " 1. amber      2. basket      3. cactus",
            "22. ivory 23. jungle 24. ladder",
            "7) walnut 8) yellow",
        ] {
            let (_, masks) = mask(row);
            assert_eq!(rules(row), ["seed phrase"], "{row}");
            assert_eq!(masks[0].original, row.trim(), "{row}");
        }
        // Prose, lists and code are left alone.
        for text in [
            "seed the database with three users before running tests",
            "Step 1. open the file",
            "please make sure your phone stays near the desk when you sign",
        ] {
            assert_eq!(mask(text), (text.to_owned(), Vec::new()), "{text}");
        }
    }

    #[test]
    fn korean_label_variants_are_masked() {
        for (text, value) in [
            ("비밀번호 확인: Ab3dEf6hJk8m", "Ab3dEf6hJk8m"),
            ("비 밀 번 호 확 인 : Ab3dEf6hJk8m", "Ab3dEf6hJk8m"),
            ("비밀번호 확인; Ab3dEf6hJk8m", "Ab3dEf6hJk8m"),
            ("비밀번호 재입력• Ab3dEf6hJk8m", "Ab3dEf6hJk8m"),
            ("API 키: 0123456789abcdef", "0123456789abcdef"),
            ("API키 0123456789abcdef", "0123456789abcdef"),
            ("인증 키：Zq9w8e7r", "Zq9w8e7r"),
            ("개인 키: Zq9w8e7r", "Zq9w8e7r"),
            ("암호: hunter22", "hunter22"),
        ] {
            let (out, masks) = mask(text);
            assert!(!out.contains(value), "{text} -> {out}");
            assert_eq!(masks.len(), 1, "{text}: {masks:?}");
        }
        for text in [
            "비밀번호 확인",
            "비밀번호 변경 완료",
            "단축키: Ctrl+C",
            "마지막 로그인: 2026-12-10 오전 9:12 (서울)",
        ] {
            assert_eq!(mask(text), (text.to_owned(), Vec::new()), "{text}");
        }
    }

    #[test]
    fn ordinary_text_is_left_alone() {
        for text in [
            "이건 뭐야? 저장 버튼입니다.",
            "비밀번호 변경",
            "비밀번호는 8자 이상이어야 합니다.",
            "암호화 설정",
            "토큰 버킷 알고리즘",
            "비 밀 번 호 찾 기",
            "비밀번호 8자 이상",
            "토큰 사용량 확인",
            "internationalization and localization",
            "C:\\Users\\name\\Documents\\report-final-version.docx",
            "The password field is empty.",
            "token bucket algorithm",
            "https://developers.openai.com/api/docs/guides/images-vision",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert_eq!(mask(text), (text.to_owned(), Vec::new()), "{text}");
        }
    }

    #[test]
    fn markers_are_not_masked_again() {
        let once = masked("password=hunter2 and sk-abcdefghijklmnopqrstuvwx");
        assert_eq!(mask(&once), (once.clone(), Vec::new()));
    }

    #[test]
    fn multiple_private_key_markers_on_one_line_keep_the_remaining_depth() {
        let begin_twice = "-----BEGIN RSA PRIVATE KEY----- -----BEGIN EC PRIVATE KEY-----";
        let end_once = "-----END EC PRIVATE KEY-----";
        let final_end = "-----END RSA PRIVATE KEY-----";

        let (begins, depth) = private_key_line_state(0, [begin_twice]);
        assert!(begins);
        assert_eq!(depth, 2);

        let (begins, depth) = private_key_line_state(depth, [end_once]);
        assert!(!begins);
        assert_eq!(depth, 1);

        let (begins, depth) = private_key_line_state(depth, [end_once, "end marker unreadable"]);
        assert!(!begins);
        assert_eq!(depth, 1, "an unreadable alternate keeps the block open");

        let (begins, depth) = private_key_line_state(depth, [final_end]);
        assert!(!begins);
        assert_eq!(depth, 0);

        let single_begin = "-----BEGIN RSA PRIVATE KEY-----";
        assert_eq!(
            private_key_line_state(0, [single_begin, single_begin]),
            (true, 1),
            "alternate readings of one marker must not add two depths"
        );
        let end_then_begin = format!("{final_end} {single_begin}");
        assert_eq!(
            private_key_line_state(0, [end_then_begin.as_str()]),
            (true, 1),
            "markers on one reading are applied in text order"
        );
    }

    #[test]
    fn pwd_beside_a_directory_word_is_not_a_secret_label() {
        // Universe Desktop's register-project dialog (docs/qa/universe-desktop-usability-2026-12-10.md).
        for name in [
            "프로젝트 PWD",
            "Working dir (PWD)",
            "PWD path",
            "작업 폴더 pwd",
        ] {
            assert!(!is_secret_label(name), "{name}");
        }
        for name in [
            "PWD",
            "pwd",
            "txtPwd",
            "Password",
            "프로젝트 비밀번호",
            "Project token",
        ] {
            assert!(is_secret_label(name), "{name}");
        }
    }

    #[test]
    fn labelled_paths_are_not_secrets() {
        for text in [
            r"PWD=C:\workspace\spectrum-qa-2026-12-10",
            "pwd: /home/user/project",
            "PWD=/home/user/projects/universe-spectrum",
            r"TOKEN_FILE=C:\keys\app.txt",
            "password: ~/secrets/db.txt",
            "SECRET_DIR=./config/local",
            r"비밀번호 파일: D:\backup\vault.kdbx",
        ] {
            assert_eq!(mask(text), (text.to_owned(), Vec::new()), "{text}");
        }
        // A value that only starts like a path, or has random parts, stays masked.
        for (text, value) in [
            ("DB_PWD=hunter2", "hunter2"),
            ("pwd: /hunter2", "/hunter2"),
            (r"password: C:\x9Kq", r"C:\x9Kq"),
            ("PWD=/Xk9qZ/aB3dEf", "/Xk9qZ/aB3dEf"),
            ("password: /AKIA7Q/secret", "/AKIA7Q/secret"),
            ("TOKEN=/a#b/c$d", "/a#b/c$d"),
        ] {
            let (out, masks) = mask(text);
            assert!(!out.contains(value), "{text} -> {out}");
            assert_eq!(rules(text), ["labelled secret"], "{text}: {masks:?}");
        }
    }

    #[test]
    fn stamped_identifiers_are_not_generic_secrets() {
        // Todo, run and branch names with dates and timestamps.
        for text in [
            "qa_fix_overmask_20261210T1530",
            "QA_RUN_20261210_153045",
            "run-20261210-153045-ab12cd",
            "fix-ocr-overmask-2026-12-10T15:30:45",
            "todo_20261210_153045_fix_login",
            "claude/qa-fix-overmask-d59509",
        ] {
            assert_eq!(mask(text), (text.to_owned(), Vec::new()), "{text}");
        }
        // Random tokens with separators: mixed case, or more than one short id.
        for token in [
            "aB3xK9mQ2-pL7vR4tY8wZ",
            "run-k8s9d0f2-x7q2m4n6-ab12cd",
            "sess_9fK2mQ7xLp4vR8tY3wZ",
        ] {
            assert_eq!(rules(token), ["high entropy"], "{token}");
        }
    }

    #[test]
    fn a_plain_word_in_a_korean_phrase_after_a_label_stays_readable() {
        for text in [
            "토큰 refresh 버그",
            "비밀번호 Reset 화면 수정",
            "API 키 rotation 정리",
        ] {
            assert_eq!(mask(text), (text.to_owned(), Vec::new()), "{text}");
        }
        for (text, value) in [
            ("비밀번호 hunter2", "hunter2"),
            ("비밀번호 sunshine", "sunshine"),
            ("토큰 abc123 확인", "abc123"),
            ("암호 Xk9qZ 저장", "Xk9qZ"),
        ] {
            let out = masked(text);
            assert!(!out.contains(value), "{text} -> {out}");
        }
    }
}
