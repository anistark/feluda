//! SPDX expression parsing and evaluation.
//!
//! Handles compound expressions like `MIT OR Apache-2.0`, `(MIT AND BSD-2-Clause)`,
//! and `GPL-2.0-only WITH Classpath-exception-2.0`.
//!
//! Operator semantics used by Feluda:
//!   - `OR`  — user may choose any alternative; compatible/non-restrictive if ANY component qualifies.
//!   - `AND` — all licenses apply simultaneously; compatible/non-restrictive only if ALL qualify.
//!   - `WITH`— exception modifier; treated as an annotation on the base license.

/// A parsed SPDX expression tree.
#[derive(Debug, Clone, PartialEq)]
pub enum SpdxExpression {
    License(String),
    With { license: String, exception: String },
    Or(Box<SpdxExpression>, Box<SpdxExpression>),
    And(Box<SpdxExpression>, Box<SpdxExpression>),
}

impl SpdxExpression {
    /// Returns all individual license IDs mentioned in the expression (no exceptions).
    #[allow(dead_code)]
    pub fn license_ids(&self) -> Vec<String> {
        match self {
            Self::License(id) => vec![id.clone()],
            Self::With { license, .. } => vec![license.clone()],
            Self::Or(a, b) | Self::And(a, b) => {
                let mut ids = a.license_ids();
                ids.extend(b.license_ids());
                ids
            }
        }
    }
}

/// Parse an SPDX expression string into an [`SpdxExpression`] tree.
///
/// Returns the original string wrapped in `License` if parsing fails, so call
/// sites degrade gracefully rather than erroring out.
pub fn parse(input: &str) -> SpdxExpression {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return SpdxExpression::License(input.to_string());
    }

    let tokens = tokenize(trimmed);
    let mut pos = 0;
    parse_or_expr(&tokens, &mut pos).unwrap_or_else(|| SpdxExpression::License(input.to_string()))
}

/// Strictly parse an SPDX expression, returning `None` when the input is not a
/// well-formed expression — unlike [`parse`], which degrades to a literal `License`
/// so lenient call sites never error.
///
/// "Well-formed" requires every token to be consumed, so bare prose such as
/// `header value` (two ids with no operator between them) is rejected. That makes
/// this the right validator for source-header tag values, where the text after the
/// `SPDX-License-Identifier:` marker might be a real expression or just a sentence
/// that happens to mention it.
pub fn parse_strict(input: &str) -> Option<SpdxExpression> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    let tokens = tokenize(trimmed);
    let mut pos = 0;
    let expr = parse_or_expr(&tokens, &mut pos)?;

    // Reject when the parser stopped before consuming every token: leftover tokens
    // mean the input was prose or otherwise malformed, not a valid expression.
    (pos == tokens.len()).then_some(expr)
}

/// Returns `true` when `input` looks like a compound SPDX expression (contains
/// ` OR `, ` AND `, ` WITH `, or parentheses) rather than a plain license ID.
pub fn is_compound(input: &str) -> bool {
    input.contains(" OR ")
        || input.contains(" AND ")
        || input.contains(" WITH ")
        || input.contains('(')
}

// ── The SPDX license list ────────────────────────────────────────────────────

/// The SPDX license and exception ids, as CycloneDX's schema lists them for `license.id`.
const LISTED_IDS: &str = include_str!("../config/spdx_license_ids.txt");

/// Every listed id, keyed by its lowercase spelling, since SPDX matches ids case insensitively but
/// a document has to spell them the way the list does.
fn listed_ids() -> &'static std::collections::HashMap<String, &'static str> {
    static IDS: std::sync::OnceLock<std::collections::HashMap<String, &'static str>> =
        std::sync::OnceLock::new();
    IDS.get_or_init(|| {
        LISTED_IDS
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|id| (id.to_ascii_lowercase(), id))
            .collect()
    })
}

/// The SPDX list's spelling of `id`, or `None` when the list has no such license or exception.
///
/// `mit` gives `MIT`. A free form name such as `SEE LICENSE IN LICENSE.txt`, or an id the list
/// does not carry yet, gives `None`: CycloneDX only accepts listed ids as `license.id`, so those
/// belong in `license.name`.
pub fn listed_id(id: &str) -> Option<&'static str> {
    listed_ids().get(&id.trim().to_ascii_lowercase()).copied()
}

/// The list's spelling of a license id inside an expression, or `None` when it is not listed.
///
/// Document local `LicenseRef-` and `DocumentRef-` ids are kept as they are, since SPDX allows
/// them anywhere in an expression, and a trailing `+` ("or later") is allowed on a listed license.
fn listed_license(id: &str) -> Option<String> {
    if id.starts_with("LicenseRef-") || id.starts_with("DocumentRef-") {
        return Some(id.to_string());
    }
    listed_id(id).map(str::to_string).or_else(|| {
        let base = id.strip_suffix('+')?;
        listed_id(base).map(|base| format!("{base}+"))
    })
}

/// Rewrite a well formed expression with every license in the list's spelling.
///
/// A license the list does not carry is handed to `unlisted`, whose answer takes its place, or
/// which rejects the whole expression by returning `None`. Exceptions have no document local
/// form in SPDX 2.x, so an unlisted exception always rejects it. `None` also means the input is
/// not an expression at all: prose such as `SEE LICENSE IN LICENSE.txt`, a dangling operator or an
/// unclosed parenthesis.
pub fn rewrite_expression(
    input: &str,
    mut unlisted: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    let tokens = tokenize(input.trim());
    // The parser forgives a `WITH` with nothing after it and an unclosed parenthesis, so both are
    // ruled out before its verdict is trusted.
    let balanced = tokens.iter().filter(|t| **t == Token::LParen).count()
        == tokens.iter().filter(|t| **t == Token::RParen).count();
    let dangling = matches!(tokens.last(), Some(Token::Or | Token::And | Token::With));
    if !balanced || dangling || parse_strict(input).is_none() {
        return None;
    }

    let mut written = String::new();
    let mut previous: Option<&Token> = None;
    for token in &tokens {
        let text = match token {
            Token::Id(id) if previous == Some(&Token::With) => listed_id(id)?.to_string(),
            Token::Id(id) => match listed_license(id) {
                Some(license) => license,
                None => unlisted(id)?,
            },
            Token::Or => "OR".to_string(),
            Token::And => "AND".to_string(),
            Token::With => "WITH".to_string(),
            Token::LParen => "(".to_string(),
            Token::RParen => ")".to_string(),
        };
        let joins = matches!(previous, None | Some(Token::LParen)) || *token == Token::RParen;
        if !joins {
            written.push(' ');
        }
        written.push_str(&text);
        previous = Some(token);
    }
    Some(written)
}

/// The expression with every license in the list's spelling, or `None` unless every license and
/// exception in it is listed. A single id counts as an expression.
pub fn listed_expression(input: &str) -> Option<String> {
    rewrite_expression(input, |_| None)
}

/// `id` without an "or later" or "only" modifier: `GPL-2.0-or-later`, `GPL-2.0-only` and
/// `GPL-2.0+` all give `GPL-2.0`.
///
/// The GitHub license table, the OSI table and the compatibility matrix are keyed by the bare id,
/// and a modifier does not change what kind of license it is.
pub fn base_id(id: &str) -> &str {
    let id = id.strip_suffix('+').unwrap_or(id);
    id.strip_suffix("-only")
        .or_else(|| id.strip_suffix("-or-later"))
        .unwrap_or(id)
}

// ── Registry wording ─────────────────────────────────────────────────────────
//
// Maven, CRAN, PyPI and NuGet state many licenses in words ("Apache License, Version 2.0",
// "GPL (>= 2)", "MIT + file LICENSE") rather than as an SPDX id. Everything below answers one
// question, "which SPDX expression does this wording name?", and answers `None` unless it can tell.

/// The SPDX license titles, `id<TAB>title` per line.
const LISTED_NAMES: &str = include_str!("../config/spdx_license_names.txt");

/// Titles registries use that are not the SPDX list's own, spelled the way [`fold`] spells them.
const TITLE_ALIASES: &[(&str, &str)] = &[
    ("expat", "MIT"),
    ("expat license", "MIT"),
    ("zlib libpng", "Zlib"),
    ("zlib libpng license", "Zlib"),
    ("python software foundation license", "PSF-2.0"),
    ("boost software license", "BSL-1.0"),
    ("cc0", "CC0-1.0"),
    ("cc0 1.0 universal", "CC0-1.0"),
    ("cc0 1.0 universal public domain dedication", "CC0-1.0"),
    ("creative commons zero", "CC0-1.0"),
    ("do what the fuck you want to public license", "WTFPL"),
];

/// A stated title is a line of text. Anything longer is a pasted license body, which the content
/// matcher in `licenses.rs` reads, not this.
const LONGEST_TITLE: usize = 200;

/// How many times a title may be taken apart (a parenthesis, then alternatives) before giving up.
const DEEPEST_SPLIT: usize = 2;

/// A license family whose members differ only by version, so its titles can be read as
/// "family, version, modifier" rather than listed one by one.
struct Family {
    /// What a member's id starts with: `GPL` for `GPL-2.0`.
    prefix: &'static str,
    /// The spellings that name the family, as folded words. Longer spellings first.
    phrases: &'static [&'static [&'static str]],
    /// Words a title may carry besides the family, a version and [`NOISE`].
    noise: &'static [&'static str],
    /// GNU licenses spell "or later" and "only" as an id suffix.
    gnu: bool,
    /// The version an unversioned title means, where there is only one answer in practice.
    default_version: Option<&'static str>,
}

/// Checked in this order, so "lesser general public license" is never read as the GPL.
const FAMILIES: &[Family] = &[
    Family {
        prefix: "AGPL",
        phrases: &[
            &["affero", "general", "public", "license"],
            &["affero", "gpl"],
            &["agpl"],
        ],
        noise: &[],
        gnu: true,
        default_version: None,
    },
    Family {
        prefix: "LGPL",
        phrases: &[
            &["library", "or", "lesser", "general", "public", "license"],
            &["lesser", "general", "public", "license"],
            // LGPL-2.0 was called the "Library" license. The name does not spell out the "L".
            &["library", "general", "public", "license"],
            &["lesser", "gpl"],
            &["library", "gpl"],
            &["lgpl"],
        ],
        noise: &[],
        gnu: true,
        default_version: None,
    },
    Family {
        prefix: "GPL",
        phrases: &[&["general", "public", "license"], &["gpl"]],
        noise: &[],
        gnu: true,
        default_version: None,
    },
    Family {
        prefix: "Apache",
        phrases: &[&["apache"], &["asl"]],
        noise: &["software", "public", "foundation"],
        gnu: false,
        default_version: None,
    },
    Family {
        prefix: "MPL",
        phrases: &[&["mozilla", "public", "license"], &["mpl"]],
        noise: &[],
        gnu: false,
        default_version: None,
    },
    Family {
        prefix: "EPL",
        phrases: &[&["eclipse", "public", "license"], &["epl"]],
        noise: &[],
        gnu: false,
        default_version: None,
    },
    Family {
        // Not an SPDX license: the Eclipse Distribution License 1.0 is BSD-3-Clause under
        // another name, which is how `family_license` answers it.
        prefix: "EDL",
        phrases: &[&["eclipse", "distribution", "license"], &["edl"]],
        noise: &[],
        gnu: false,
        default_version: None,
    },
    Family {
        prefix: "CDDL",
        phrases: &[
            &["common", "development", "and", "distribution", "license"],
            &["cddl"],
        ],
        noise: &[],
        gnu: false,
        // A bare CDDL has always been reported as 1.0. Changing it would move reports nobody
        // asked about.
        default_version: Some("1.0"),
    },
];

/// Words that say nothing about which license a title names.
const NOISE: &[&str] = &["the", "license", "licenses", "version", "v", "gnu"];

/// Spellings of "or later", longest first.
const OR_LATER: &[&[&str]] = &[
    &["or", "any", "later", "version"],
    &["or", "later", "version"],
    &["or", "any", "later"],
    &["or", "later"],
    &["or", "newer"],
    &["or", "greater"],
    &["or", "higher"],
];

/// Spellings of the classpath exception, longest first.
const CLASSPATH_EXCEPTION: &[&[&str]] = &[
    &["with", "the", "classpath", "exception"],
    &["with", "classpath", "exception"],
    &["w", "classpath", "exception"],
    &["classpath", "exception"],
    &["with", "cpe"],
    &["w", "cpe"],
];

/// A title read as a member of a [`Family`].
struct FamilyTitle {
    family: &'static Family,
    version: Option<String>,
    or_later: bool,
    only: bool,
    classpath_exception: bool,
}

fn compiled(
    cell: &'static std::sync::OnceLock<regex::Regex>,
    pattern: &str,
) -> &'static regex::Regex {
    cell.get_or_init(|| regex::Regex::new(pattern).expect("a constant pattern"))
}

/// A title in one spelling: lowercase words separated by single spaces, punctuation gone apart from
/// the `.` inside a version and a `+`, `licence` spelled `license`, a leading "the" dropped.
fn fold(text: &str) -> String {
    let lower = text.to_lowercase().replace("licence", "license");
    let spaced: String = lower
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '+' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let mut words: Vec<&str> = spaced
        .split_whitespace()
        .map(|word| word.trim_matches('.'))
        .filter(|word| !word.is_empty())
        .collect();
    if words.len() > 1 && words[0] == "the" {
        words.remove(0);
    }
    words.join(" ")
}

/// Every known title, folded, with the id it names in the list's spelling.
fn listed_names() -> &'static std::collections::HashMap<String, &'static str> {
    static NAMES: std::sync::OnceLock<std::collections::HashMap<String, &'static str>> =
        std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let listed = LISTED_NAMES
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split_once('\t'))
            // A title whose id the id list does not carry yet cannot be written to an SBOM.
            .filter_map(|(id, title)| Some((fold(title), listed_id(id)?)));
        let aliases = TITLE_ALIASES
            .iter()
            .filter_map(|(title, id)| Some(((*title).to_string(), listed_id(id)?)));
        listed.chain(aliases).collect()
    })
}

/// Remove every run of `words` that spells `phrase`. Returns whether there was one.
fn remove_phrase(words: &mut Vec<String>, phrase: &[&str]) -> bool {
    let mut found = false;
    let mut at = 0;
    while at + phrase.len() <= words.len() {
        if words[at..at + phrase.len()]
            .iter()
            .zip(phrase)
            .all(|(word, expected)| word == expected)
        {
            words.drain(at..at + phrase.len());
            found = true;
        } else {
            at += 1;
        }
    }
    found
}

fn is_version(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_digit())
        && word.chars().all(|c| c.is_ascii_digit() || c == '.')
}

/// Read a title as "family, version, modifier", or `None` when it says anything else.
///
/// Every word has to be accounted for. "Apache 2.0 or MIT" names the Apache family and a version,
/// but it is not the Apache license, so the leftover words reject it rather than being ignored.
/// That strictness is what the substring rules this replaced did not have.
fn family_title(text: &str) -> Option<FamilyTitle> {
    static CONSTRAINT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static GLUED: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

    // CRAN states a version as a constraint: `GPL (>= 2)`, `Apache License (== 2.0)`.
    let constraint = compiled(&CONSTRAINT, r"\(\s*(>=|==|<=|>|<)\s*([0-9][0-9.]*)\s*\)");
    let mut or_later = false;
    let mut text = text.to_string();
    if let Some(found) = constraint.captures(&text) {
        match &found[1] {
            ">=" => or_later = true,
            "==" => {}
            // "Newer than 2" and "up to 2" have no SPDX spelling.
            _ => return None,
        }
        let version = found[2].to_string();
        text = constraint
            .replace(&text, format!(" {version} "))
            .into_owned();
    }

    // `gplv2`, `gpl2`, `lgpl2.1+`, `apache2` and `v2.0` are a name and a version written as one word.
    let glued = compiled(&GLUED, r"^([a-z]*?)v?([0-9]+(?:\.[0-9]+)*)(\+?)$");
    let mut classpath_exception = false;
    let mut words: Vec<String> = Vec::new();
    for word in fold(&text).split(' ') {
        // `GPLv2+CE`: the classpath exception, abbreviated and glued on.
        let word = match word.strip_suffix("+ce") {
            Some(rest) => {
                classpath_exception = true;
                rest
            }
            None => word,
        };
        match glued.captures(word) {
            Some(parts) => {
                if !parts[1].is_empty() {
                    words.push(parts[1].to_string());
                }
                words.push(parts[2].to_string());
                or_later |= !parts[3].is_empty();
            }
            None => words.push(word.to_string()),
        }
    }

    for phrase in OR_LATER {
        or_later |= remove_phrase(&mut words, phrase);
    }
    for phrase in CLASSPATH_EXCEPTION {
        classpath_exception |= remove_phrase(&mut words, phrase);
    }
    let only = remove_phrase(&mut words, &["only"]);

    let family = FAMILIES.iter().find(|family| {
        family
            .phrases
            .iter()
            .any(|phrase| words.windows(phrase.len()).any(|run| run == *phrase))
    })?;
    // A title often names its family twice, "GNU General Public License v3 (GPLv3)".
    for phrase in family.phrases {
        remove_phrase(&mut words, phrase);
    }

    let mut version: Option<String> = None;
    for word in &words {
        if is_version(word) {
            // Stated twice is fine. Two different versions is two licenses.
            if version.as_ref().is_some_and(|seen| seen != word) {
                return None;
            }
            version = Some(word.clone());
        } else if !NOISE.contains(&word.as_str()) && !family.noise.contains(&word.as_str()) {
            return None;
        }
    }

    Some(FamilyTitle {
        family,
        version,
        or_later,
        only,
        classpath_exception,
    })
}

/// The SPDX expression a family title names, or `None` when the title leaves the version open or
/// names a version the SPDX list does not have.
fn family_license(text: &str) -> Option<String> {
    let title = family_title(text)?;
    let prefix = title.family.prefix;

    let version = title
        .version
        .as_deref()
        .or(title.family.default_version)
        // The classpath exception is OpenJDK's, which is GPL 2.
        .or((title.classpath_exception && prefix == "GPL").then_some("2.0"))?;
    let version = if version.contains('.') {
        version.to_string()
    } else {
        format!("{version}.0")
    };

    if prefix == "EDL" {
        let plain = !title.or_later && !title.only && !title.classpath_exception;
        return (version == "1.0" && plain).then(|| "BSD-3-Clause".to_string());
    }

    let base = listed_id(&format!("{prefix}-{version}"))?;
    let license = match (title.family.gnu, title.or_later, title.only) {
        (_, true, true) => return None,
        (true, true, _) => listed_id(&format!("{base}-or-later"))?.to_string(),
        (true, _, true) => listed_id(&format!("{base}-only"))?.to_string(),
        (false, true, _) => format!("{base}+"),
        (false, _, true) => return None,
        _ => base.to_string(),
    };

    if !title.classpath_exception {
        return Some(license);
    }
    match prefix {
        "GPL" => Some(format!("{license} WITH Classpath-exception-2.0")),
        // An exception has never moved an LGPL title out of its own id here, and the exception
        // only loosens the license, so the plain id is the careful answer.
        "LGPL" => Some(license),
        _ => None,
    }
}

/// A BSD title by its clause count, or `None` for a plain "BSD", which could be any of them.
fn bsd_license(folded: &str) -> Option<String> {
    let mut clauses: Option<&'static str> = None;
    let mut named = false;
    for word in folded.split(' ') {
        let stated = match word {
            "bsd" => {
                named = true;
                continue;
            }
            "license" | "the" | "clause" => continue,
            "0" | "zero" => "0BSD",
            "2" | "two" | "simplified" => "BSD-2-Clause",
            "freebsd" => {
                named = true;
                "BSD-2-Clause"
            }
            "3" | "three" | "new" | "revised" | "modified" => "BSD-3-Clause",
            "4" | "four" | "original" => "BSD-4-Clause",
            _ => return None,
        };
        if clauses.is_some_and(|seen| seen != stated) {
            return None;
        }
        clauses = Some(stated);
    }
    named
        .then_some(clauses)
        .flatten()
        .and_then(listed_id)
        .map(str::to_string)
}

/// The two licenses `jakarta.*` and `javax.*` artifacts state as one name: "CDDL + GPLv2 with
/// classpath exception", "CDDL/GPLv2+CE", "Dual license consisting of the CDDL v1.1 and GPL v2".
///
/// Kept as a rule of its own because no general reading gets it right: the name says "and" or
/// "+" where it means a choice, and leaves the versions out.
fn cddl_or_gpl(text: &str) -> Option<String> {
    let upper = text
        .to_uppercase()
        .replace("COMMON DEVELOPMENT AND DISTRIBUTION LICENSE", "CDDL")
        .replace("GENERAL PUBLIC LICENSE", "GPL");
    if !upper.contains("CDDL") || !upper.contains("GPL") {
        return None;
    }
    // The name usually carries no version, and these artifacts link to
    // `oss.oracle.com/licenses/CDDL+GPL-1.1`, so 1.1 unless it says 1.0.
    let cddl = if upper.contains("1.0") {
        "CDDL-1.0"
    } else {
        "CDDL-1.1"
    };
    Some(format!("{cddl} OR GPL-2.0 WITH Classpath-exception-2.0"))
}

/// A title in parentheses is the license's short name, "The MIT License (MIT)", so the two halves
/// are read apart and have to agree.
fn parenthesised(text: &str, depth: usize) -> Option<String> {
    static GROUP: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let group = compiled(&GROUP, r"^(.*?)\(([^()]*)\)(.*)$");

    let parts = group.captures(text)?;
    let inside = parts[2].trim();
    if inside.starts_with(['<', '>', '=']) {
        return None;
    }
    let outside = format!("{} {}", &parts[1], &parts[3]);

    match (
        stated_license(&outside, depth + 1),
        stated_license(inside, depth + 1),
    ) {
        (Some(outer), Some(inner)) if outer == inner => Some(outer),
        // "GNU General Public License v2 or later (GPLv2)": one half is only less exact.
        (Some(outer), Some(inner)) if outer.starts_with(&inner) => Some(outer),
        (Some(outer), Some(inner)) if inner.starts_with(&outer) => Some(inner),
        (Some(_), Some(_)) => None,
        // "ISC License (ISCL)" carries an abbreviation SPDX does not use. "MIT (modified)" carries
        // a remark, and a remark may change the terms, so only a short name is passed over.
        (Some(outer), None) => {
            let short_name = !inside.contains(char::is_whitespace)
                && inside
                    .chars()
                    .any(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
            short_name.then_some(outer)
        }
        (None, inner) => inner,
    }
}

/// A choice of licenses: CRAN's `GPL-2 | GPL-3`, Cargo's old `MIT/Apache-2.0`, "Apache-2.0 or MIT".
///
/// Every alternative has to be a license this module can name. "and" is not read: a registry
/// title uses it for a choice as often as for a combination.
fn alternatives(text: &str, depth: usize) -> Option<String> {
    static PROSE_OR: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let prose_or = compiled(&PROSE_OR, r"(?i)\s+or\s+");

    let candidates: [Vec<&str>; 3] = [
        text.split('|').collect(),
        prose_or.split(text).collect(),
        text.split('/').collect(),
    ];
    candidates
        .iter()
        .filter(|parts| parts.len() > 1)
        .find_map(|parts| {
            let mapped: Option<Vec<String>> = parts
                .iter()
                .map(|part| stated_license(part, depth + 1))
                .collect();
            let joined = mapped?
                .into_iter()
                .map(|license| {
                    if license.contains(" AND ") {
                        format!("({license})")
                    } else {
                        license
                    }
                })
                .collect::<Vec<_>>()
                .join(" OR ");
            Some(joined)
        })
}

fn stated_license(text: &str, depth: usize) -> Option<String> {
    static CRAN_FILE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(expression) = listed_expression(text) {
        return Some(expression);
    }
    if text.len() > LONGEST_TITLE || text.contains('\n') {
        return None;
    }
    if let Some(dual) = cddl_or_gpl(text) {
        return Some(dual);
    }

    // CRAN's MIT and BSD entries are templates, completed by a LICENSE file naming the copyright
    // holder: `MIT + file LICENSE` is MIT. On any other license the file adds terms of its own,
    // so that wording is left as written. A `|` makes it a choice, whose alternatives are read
    // one at a time further down.
    let cran_file = compiled(&CRAN_FILE, r"(?i)^([^|]*?)\s*\+\s*file\s+licen[cs]e$");
    if let Some(parts) = cran_file.captures(text) {
        return stated_license(&parts[1], depth)
            .filter(|id| matches!(id.as_str(), "MIT" | "BSD-2-Clause" | "BSD-3-Clause"));
    }

    let folded = fold(text);
    // Folding drops a version constraint's operator, and `Apache License (>= 2.0)` is not the
    // title "Apache License 2.0".
    let constrained = text.contains(['<', '>', '=']);
    if let Some(id) = listed_names().get(&folded).filter(|_| !constrained) {
        return Some((*id).to_string());
    }
    if let Some(license) = family_license(text).or_else(|| bsd_license(&folded)) {
        return Some(license);
    }
    // "Apache 2.0", "CC BY-SA 4.0", "BSD 3-Clause": an id written with spaces.
    if let Some(id) = listed_id(&folded.replace(' ', "-")) {
        return Some(id.to_string());
    }

    if depth >= DEEPEST_SPLIT {
        return None;
    }
    parenthesised(text, depth).or_else(|| alternatives(text, depth))
}

/// The SPDX expression a registry's wording names, or `None` when it cannot be told.
///
/// Reads listed ids and expressions in any case (`apache-2.0`), SPDX titles ("Mozilla Public
/// License 2.0"), and the forms registries use: Maven titles ("Apache License, Version 2.0",
/// "Eclipse Public License - v 2.0"), CRAN entries (`GPL (>= 2)` is `GPL-2.0-or-later`,
/// `MIT + file LICENSE` is `MIT`, `GPL-2 | GPL-3` is a choice) and PyPI classifier titles ("GNU
/// General Public License v3 or later (GPLv3+)").
///
/// A GNU title with no "only" or "or later" gives the bare id (`GPL-3.0`), which is all the title
/// says. Wording that leaves the license open stays unmapped: an unversioned "GNU General Public
/// License", a plain "BSD", "Apache Software License". So does anything with words this cannot
/// account for, since a wrong id is worse than the registry's own text.
pub fn stated_to_expression(stated: &str) -> Option<String> {
    stated_license(stated, 0)
}

/// The newest id of the GNU family an unversioned title names: "GNU Lesser General Public License"
/// gives `LGPL-3.0`.
///
/// For classification only. Every version of a GNU license is copyleft, so the family is enough to
/// say a dependency is restrictive even though it is not enough to name an id.
pub fn unversioned_gnu_license(stated: &str) -> Option<&'static str> {
    let stated = stated.trim();
    if stated.len() > LONGEST_TITLE || stated.contains('\n') {
        return None;
    }
    let title = family_title(stated)?;
    if title.version.is_some() || !title.family.gnu {
        return None;
    }
    match title.family.prefix {
        "GPL" => Some("GPL-3.0"),
        "LGPL" => Some("LGPL-3.0"),
        "AGPL" => Some("AGPL-3.0"),
        _ => None,
    }
}

/// The licenses a CRAN entry names beside `file LICENSE`: `GPL-3 + file LICENSE` and
/// `GPL-3 | file LICENSE` both give `GPL-3.0`.
///
/// For classification only. The file can add terms or be a license of its own, which is why the
/// entry has no id, but a named license is enough to say a dependency is restrictive. `None` when
/// the entry has no `file LICENSE`, names nothing else or has a part this module can't name.
pub fn named_beside_license_file(stated: &str) -> Option<String> {
    static FILE_PART: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();

    let file_part = compiled(&FILE_PART, r"(?i)(^|\+)\s*file\s+licen[cs]e$");
    if stated.len() > LONGEST_TITLE || !stated.split('|').any(|p| file_part.is_match(p.trim())) {
        return None;
    }
    let named: Option<Vec<String>> = stated
        .split('|')
        .map(|part| file_part.replace(part.trim(), "").trim().to_string())
        .filter(|license| !license.is_empty())
        .map(|license| {
            stated_to_expression(&license)
                .or_else(|| unversioned_gnu_license(&license).map(str::to_string))
        })
        .collect();
    named
        .filter(|licenses| !licenses.is_empty())
        .map(|licenses| licenses.join(" OR "))
}

// ── Tokeniser ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Id(String),
    Or,
    And,
    With,
    LParen,
    RParen,
}

fn tokenize(input: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(&ch) = chars.peek() {
        match ch {
            '(' => {
                chars.next();
                tokens.push(Token::LParen);
            }
            ')' => {
                chars.next();
                tokens.push(Token::RParen);
            }
            ' ' | '\t' => {
                chars.next();
            }
            _ => {
                // Peek-based accumulation so delimiters are never consumed by this branch.
                let mut word = String::new();
                while let Some(&c) = chars.peek() {
                    if c == ' ' || c == '\t' || c == '(' || c == ')' {
                        break;
                    }
                    word.push(c);
                    chars.next();
                }
                match word.as_str() {
                    "OR" => tokens.push(Token::Or),
                    "AND" => tokens.push(Token::And),
                    "WITH" => tokens.push(Token::With),
                    _ => tokens.push(Token::Id(word)),
                }
            }
        }
    }
    tokens
}

// ── Recursive descent parser ─────────────────────────────────────────────────

fn parse_or_expr(tokens: &[Token], pos: &mut usize) -> Option<SpdxExpression> {
    let mut left = parse_and_expr(tokens, pos)?;

    while *pos < tokens.len() {
        if tokens[*pos] == Token::Or {
            *pos += 1;
            let right = parse_and_expr(tokens, pos)?;
            left = SpdxExpression::Or(Box::new(left), Box::new(right));
        } else {
            break;
        }
    }
    Some(left)
}

fn parse_and_expr(tokens: &[Token], pos: &mut usize) -> Option<SpdxExpression> {
    let mut left = parse_with_expr(tokens, pos)?;

    while *pos < tokens.len() {
        if tokens[*pos] == Token::And {
            *pos += 1;
            let right = parse_with_expr(tokens, pos)?;
            left = SpdxExpression::And(Box::new(left), Box::new(right));
        } else {
            break;
        }
    }
    Some(left)
}

fn parse_with_expr(tokens: &[Token], pos: &mut usize) -> Option<SpdxExpression> {
    let base = parse_primary(tokens, pos)?;

    if *pos < tokens.len() && tokens[*pos] == Token::With {
        *pos += 1;
        if let Some(Token::Id(exception)) = tokens.get(*pos) {
            let exception = exception.clone();
            *pos += 1;
            if let SpdxExpression::License(license) = base {
                return Some(SpdxExpression::With { license, exception });
            }
        }
    }
    Some(base)
}

fn parse_primary(tokens: &[Token], pos: &mut usize) -> Option<SpdxExpression> {
    match tokens.get(*pos)? {
        Token::LParen => {
            *pos += 1;
            let expr = parse_or_expr(tokens, pos)?;
            if tokens.get(*pos) == Some(&Token::RParen) {
                *pos += 1;
            }
            Some(expr)
        }
        Token::Id(id) => {
            let id = id.clone();
            *pos += 1;
            Some(SpdxExpression::License(id))
        }
        _ => None,
    }
}

// ── Compatibility / restrictiveness evaluation ────────────────────────────────

/// Evaluate compatibility of an SPDX expression against the project license.
///
/// - `OR`  → compatible if ANY branch is compatible.
/// - `AND` → compatible only if ALL branches are compatible.
/// - Plain or `WITH` → delegate to the base license check.
pub fn expression_compatibility(
    expr: &SpdxExpression,
    project_license: &str,
    strict: bool,
    check_fn: &dyn Fn(&str, &str, bool) -> crate::licenses::LicenseCompatibility,
) -> crate::licenses::LicenseCompatibility {
    use crate::licenses::LicenseCompatibility;

    match expr {
        SpdxExpression::License(id) => check_fn(id, project_license, strict),
        SpdxExpression::With { license, .. } => check_fn(license, project_license, strict),

        SpdxExpression::Or(a, b) => {
            let ca = expression_compatibility(a, project_license, strict, check_fn);
            let cb = expression_compatibility(b, project_license, strict, check_fn);
            match (ca, cb) {
                (LicenseCompatibility::Compatible, _) | (_, LicenseCompatibility::Compatible) => {
                    LicenseCompatibility::Compatible
                }
                (LicenseCompatibility::Unknown, _) | (_, LicenseCompatibility::Unknown) => {
                    LicenseCompatibility::Unknown
                }
                _ => LicenseCompatibility::Incompatible,
            }
        }

        SpdxExpression::And(a, b) => {
            let ca = expression_compatibility(a, project_license, strict, check_fn);
            let cb = expression_compatibility(b, project_license, strict, check_fn);
            match (ca, cb) {
                (LicenseCompatibility::Incompatible, _)
                | (_, LicenseCompatibility::Incompatible) => LicenseCompatibility::Incompatible,
                (LicenseCompatibility::Compatible, LicenseCompatibility::Compatible) => {
                    LicenseCompatibility::Compatible
                }
                _ => LicenseCompatibility::Unknown,
            }
        }
    }
}

/// Evaluate restrictiveness of an SPDX expression.
///
/// - `OR`  → not restrictive if ANY branch is not restrictive (user can choose the permissive option).
/// - `AND` → restrictive if ANY branch is restrictive (all licenses apply).
pub fn expression_is_restrictive(expr: &SpdxExpression, check_fn: &dyn Fn(&str) -> bool) -> bool {
    match expr {
        SpdxExpression::License(id) => check_fn(id),
        SpdxExpression::With { license, .. } => check_fn(license),
        SpdxExpression::Or(a, b) => {
            expression_is_restrictive(a, check_fn) && expression_is_restrictive(b, check_fn)
        }
        SpdxExpression::And(a, b) => {
            expression_is_restrictive(a, check_fn) || expression_is_restrictive(b, check_fn)
        }
    }
}

/// Evaluate OSI status of an SPDX expression.
///
/// - `OR`  → approved if ANY branch is approved.
/// - `AND` → approved only if ALL branches are approved.
pub fn expression_osi_status(
    expr: &SpdxExpression,
    check_fn: &dyn Fn(&str) -> crate::licenses::OsiStatus,
) -> crate::licenses::OsiStatus {
    use crate::licenses::OsiStatus;

    match expr {
        SpdxExpression::License(id) => check_fn(id),
        SpdxExpression::With { license, .. } => check_fn(license),

        SpdxExpression::Or(a, b) => {
            let sa = expression_osi_status(a, check_fn);
            let sb = expression_osi_status(b, check_fn);
            match (sa, sb) {
                (OsiStatus::Approved, _) | (_, OsiStatus::Approved) => OsiStatus::Approved,
                (OsiStatus::Unknown, _) | (_, OsiStatus::Unknown) => OsiStatus::Unknown,
                _ => OsiStatus::NotApproved,
            }
        }

        SpdxExpression::And(a, b) => {
            let sa = expression_osi_status(a, check_fn);
            let sb = expression_osi_status(b, check_fn);
            match (sa, sb) {
                (OsiStatus::NotApproved, _) | (_, OsiStatus::NotApproved) => OsiStatus::NotApproved,
                (OsiStatus::Approved, OsiStatus::Approved) => OsiStatus::Approved,
                _ => OsiStatus::Unknown,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_bundled_list_is_well_formed() {
        let ids: Vec<&str> = LISTED_IDS
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        // Every id once, whatever its case, or lookups would depend on which spelling came last.
        assert_eq!(listed_ids().len(), ids.len());
        assert!(
            ids.len() > 600,
            "only {} ids; is the list truncated?",
            ids.len()
        );
        for id in &ids {
            assert_eq!(id.trim(), *id);
            assert!(!id.contains(' '), "{id:?}");
        }
    }

    #[test]
    fn test_listed_id_uses_the_lists_spelling() {
        assert_eq!(listed_id("MIT"), Some("MIT"));
        assert_eq!(listed_id("mit"), Some("MIT"));
        assert_eq!(listed_id(" apache-2.0 "), Some("Apache-2.0"));
        // Deprecated ids are still on the list, and exceptions are too.
        assert_eq!(listed_id("GPL-2.0+"), Some("GPL-2.0+"));
        assert_eq!(
            listed_id("Classpath-exception-2.0"),
            Some("Classpath-exception-2.0")
        );

        assert_eq!(listed_id("SEE LICENSE IN LICENSE.txt"), None);
        assert_eq!(listed_id("Custom-1.0"), None);
        assert_eq!(listed_id("LicenseRef-acme"), None);
        assert_eq!(listed_id(""), None);
    }

    #[test]
    fn test_listed_expressions() {
        let listed = |input: &str| listed_expression(input);

        assert_eq!(
            listed("MIT OR Apache-2.0").as_deref(),
            Some("MIT OR Apache-2.0")
        );
        assert_eq!(
            listed("(MIT AND BSD-3-Clause) OR GPL-2.0-only").as_deref(),
            Some("(MIT AND BSD-3-Clause) OR GPL-2.0-only")
        );
        assert_eq!(
            listed("GPL-2.0-only WITH classpath-exception-2.0").as_deref(),
            Some("GPL-2.0-only WITH Classpath-exception-2.0")
        );
        assert_eq!(
            listed("LicenseRef-acme OR mit").as_deref(),
            Some("LicenseRef-acme OR MIT")
        );
        assert_eq!(
            listed("apache-2.0+ AND MIT").as_deref(),
            Some("Apache-2.0+ AND MIT")
        );
        assert_eq!(listed(" ( MIT  OR ISC ) ").as_deref(), Some("(MIT OR ISC)"));
        // A single id is an expression too.
        assert_eq!(listed("mit").as_deref(), Some("MIT"));

        // Prose joined by an operator is not an expression.
        assert_eq!(listed("Apache License 2.0 OR MIT"), None);
        assert_eq!(listed("SEE LICENSE IN LICENSE.txt"), None);
        assert_eq!(listed("Custom-1.0 OR MIT"), None);
        // An exception has to be a listed exception.
        assert_eq!(listed("MIT WITH Custom-exception"), None);
        // Malformed shapes the lenient parser would forgive.
        assert_eq!(listed("MIT OR"), None);
        assert_eq!(listed("MIT WITH"), None);
        assert_eq!(listed("(MIT OR Apache-2.0"), None);
    }

    #[test]
    fn test_unlisted_licenses_are_rewritten_in_place() {
        let referenced = rewrite_expression("Custom-1.0 OR (mit AND Other-2)", |id| {
            Some(format!("LicenseRef-{id}"))
        });
        assert_eq!(
            referenced.as_deref(),
            Some("LicenseRef-Custom-1.0 OR (MIT AND LicenseRef-Other-2)")
        );

        // An unlisted exception has nowhere to go.
        assert_eq!(
            rewrite_expression("MIT WITH Custom-exception", |id| Some(id.to_string())),
            None
        );
    }

    #[test]
    fn test_parse_simple() {
        assert_eq!(parse("MIT"), SpdxExpression::License("MIT".to_string()));
    }

    #[test]
    fn test_parse_or() {
        assert_eq!(
            parse("MIT OR Apache-2.0"),
            SpdxExpression::Or(
                Box::new(SpdxExpression::License("MIT".to_string())),
                Box::new(SpdxExpression::License("Apache-2.0".to_string())),
            )
        );
    }

    #[test]
    fn test_parse_strict_accepts_valid() {
        assert!(parse_strict("MIT").is_some());
        assert!(parse_strict("MIT OR Apache-2.0").is_some());
        assert!(parse_strict("(MIT OR Apache-2.0)").is_some());
        assert!(parse_strict("GPL-2.0-only WITH Classpath-exception-2.0").is_some());
    }

    #[test]
    fn test_parse_strict_rejects_prose_and_empty() {
        // Two bare ids with no operator leave tokens unconsumed → rejected.
        assert!(parse_strict("header value").is_none());
        assert!(parse_strict("this is not a license").is_none());
        assert!(parse_strict("").is_none());
        assert!(parse_strict("   ").is_none());
    }

    #[test]
    fn test_parse_and() {
        assert_eq!(
            parse("MIT AND BSD-2-Clause"),
            SpdxExpression::And(
                Box::new(SpdxExpression::License("MIT".to_string())),
                Box::new(SpdxExpression::License("BSD-2-Clause".to_string())),
            )
        );
    }

    #[test]
    fn test_parse_with() {
        assert_eq!(
            parse("GPL-2.0-only WITH Classpath-exception-2.0"),
            SpdxExpression::With {
                license: "GPL-2.0-only".to_string(),
                exception: "Classpath-exception-2.0".to_string(),
            }
        );
    }

    #[test]
    fn test_parse_parenthesized() {
        let expr = parse("(MIT OR Apache-2.0)");
        assert_eq!(
            expr,
            SpdxExpression::Or(
                Box::new(SpdxExpression::License("MIT".to_string())),
                Box::new(SpdxExpression::License("Apache-2.0".to_string())),
            )
        );
    }

    #[test]
    fn test_parse_nested() {
        let expr = parse("(MIT OR Apache-2.0) AND BSD-2-Clause");
        assert_eq!(
            expr,
            SpdxExpression::And(
                Box::new(SpdxExpression::Or(
                    Box::new(SpdxExpression::License("MIT".to_string())),
                    Box::new(SpdxExpression::License("Apache-2.0".to_string())),
                )),
                Box::new(SpdxExpression::License("BSD-2-Clause".to_string())),
            )
        );
    }

    #[test]
    fn test_parse_triple_or() {
        let expr = parse("MIT OR Apache-2.0 OR BSD-2-Clause");
        let ids = match expr {
            SpdxExpression::Or(left, right) => {
                let mut ids = left.license_ids();
                ids.extend(right.license_ids());
                ids
            }
            _ => panic!("expected Or"),
        };
        assert!(ids.contains(&"MIT".to_string()));
        assert!(ids.contains(&"Apache-2.0".to_string()));
        assert!(ids.contains(&"BSD-2-Clause".to_string()));
    }

    #[test]
    fn test_license_ids_or() {
        let expr = parse("MIT OR Apache-2.0");
        let ids = expr.license_ids();
        assert_eq!(ids, vec!["MIT", "Apache-2.0"]);
    }

    #[test]
    fn test_license_ids_with() {
        let expr = parse("GPL-2.0-only WITH Classpath-exception-2.0");
        assert_eq!(expr.license_ids(), vec!["GPL-2.0-only"]);
    }

    #[test]
    fn test_is_compound() {
        assert!(is_compound("MIT OR Apache-2.0"));
        assert!(is_compound("MIT AND BSD-2-Clause"));
        assert!(is_compound("GPL-2.0-only WITH Classpath-exception-2.0"));
        assert!(is_compound("(MIT OR Apache-2.0)"));
        assert!(!is_compound("MIT"));
        assert!(!is_compound("Apache-2.0"));
    }

    #[test]
    fn test_expression_compatibility_or_one_compatible() {
        use crate::licenses::LicenseCompatibility;

        let expr = parse("MIT OR GPL-3.0");
        let result = expression_compatibility(&expr, "MIT", false, &|dep, proj, _| {
            if dep == "MIT" && proj == "MIT" {
                LicenseCompatibility::Compatible
            } else {
                LicenseCompatibility::Incompatible
            }
        });
        assert_eq!(result, LicenseCompatibility::Compatible);
    }

    #[test]
    fn test_expression_compatibility_and_one_incompatible() {
        use crate::licenses::LicenseCompatibility;

        let expr = parse("MIT AND GPL-3.0");
        let result = expression_compatibility(&expr, "MIT", false, &|dep, proj, _| {
            if dep == "MIT" && proj == "MIT" {
                LicenseCompatibility::Compatible
            } else {
                LicenseCompatibility::Incompatible
            }
        });
        assert_eq!(result, LicenseCompatibility::Incompatible);
    }

    #[test]
    fn test_expression_is_restrictive_or_one_permissive() {
        let expr = parse("MIT OR GPL-3.0");
        let result = expression_is_restrictive(&expr, &|id| id == "GPL-3.0");
        assert!(
            !result,
            "OR with one permissive option should not be restrictive"
        );
    }

    #[test]
    fn test_expression_is_restrictive_and_one_restrictive() {
        let expr = parse("MIT AND GPL-3.0");
        let result = expression_is_restrictive(&expr, &|id| id == "GPL-3.0");
        assert!(
            result,
            "AND with one restrictive component should be restrictive"
        );
    }

    #[test]
    fn test_expression_osi_status_or_one_approved() {
        use crate::licenses::OsiStatus;

        let expr = parse("MIT OR LicenseRef-Custom");
        let result = expression_osi_status(&expr, &|id| {
            if id == "MIT" {
                OsiStatus::Approved
            } else {
                OsiStatus::Unknown
            }
        });
        assert_eq!(result, OsiStatus::Approved);
    }

    #[test]
    fn test_expression_osi_status_and_one_not_approved() {
        use crate::licenses::OsiStatus;

        let expr = parse("MIT AND LicenseRef-Custom");
        let result = expression_osi_status(&expr, &|id| {
            if id == "MIT" {
                OsiStatus::Approved
            } else {
                OsiStatus::NotApproved
            }
        });
        assert_eq!(result, OsiStatus::NotApproved);
    }

    // ── Registry wording ────────────────────────────────────────────────────

    #[track_caller]
    fn assert_stated(cases: &[(&str, Option<&str>)]) {
        for (stated, expected) in cases {
            assert_eq!(
                stated_to_expression(stated).as_deref(),
                *expected,
                "{stated:?}"
            );
        }
    }

    #[test]
    fn test_the_bundled_titles_are_well_formed() {
        let lines: Vec<&str> = LISTED_NAMES
            .lines()
            .filter(|line| !line.starts_with('#'))
            .collect();
        assert!(lines.len() > 600, "only {} titles", lines.len());

        // Two licenses folding to one title would make the answer depend on file order.
        let mut seen = std::collections::HashMap::new();
        for line in &lines {
            let (id, title) = line.split_once('\t').expect("id, a tab, then the title");
            assert!(!title.trim().is_empty(), "{id} has no title");
            if listed_id(id).is_none() {
                continue;
            }
            if let Some(other) = seen.insert(fold(title), id) {
                panic!("{id} and {other} share the title {title:?}");
            }
        }
        for (title, id) in TITLE_ALIASES {
            assert!(
                listed_id(id).is_some(),
                "alias {title:?} names unlisted {id}"
            );
            assert_eq!(fold(title), *title, "alias {title:?} is not folded");
        }
    }

    #[test]
    fn test_ids_and_expressions_take_the_lists_spelling() {
        assert_stated(&[
            ("MIT", Some("MIT")),
            ("  mit  ", Some("MIT")),
            ("APACHE-2.0", Some("Apache-2.0")),
            ("gpl-3.0", Some("GPL-3.0")),
            ("GPL-2.0-or-later", Some("GPL-2.0-or-later")),
            ("mit OR apache-2.0", Some("MIT OR Apache-2.0")),
            (
                "GPL-2.0-only WITH Classpath-exception-2.0",
                Some("GPL-2.0-only WITH Classpath-exception-2.0"),
            ),
            ("LicenseRef-custom", Some("LicenseRef-custom")),
        ]);
    }

    #[test]
    fn test_spdx_titles_name_their_id() {
        assert_stated(&[
            ("MIT License", Some("MIT")),
            ("The MIT License", Some("MIT")),
            ("Apache License 2.0", Some("Apache-2.0")),
            ("Mozilla Public License 2.0", Some("MPL-2.0")),
            ("ISC License", Some("ISC")),
            ("The Unlicense", Some("Unlicense")),
            ("zlib License", Some("Zlib")),
            ("Boost Software License 1.0", Some("BSL-1.0")),
            (
                "BSD 3-Clause \"New\" or \"Revised\" License",
                Some("BSD-3-Clause"),
            ),
            ("GNU General Public License v3.0 only", Some("GPL-3.0-only")),
            (
                "GNU General Public License v3.0 or later",
                Some("GPL-3.0-or-later"),
            ),
            ("European Union Public Licence 1.2", Some("EUPL-1.2")),
            ("Creative Commons Zero v1.0 Universal", Some("CC0-1.0")),
        ]);
    }

    #[test]
    fn test_maven_titles() {
        assert_stated(&[
            ("Apache License, Version 2.0", Some("Apache-2.0")),
            (
                "The Apache Software License, Version 2.0",
                Some("Apache-2.0"),
            ),
            ("Apache 2.0", Some("Apache-2.0")),
            ("Apache 2", Some("Apache-2.0")),
            ("Apache License v2.0", Some("Apache-2.0")),
            ("ASL 2.0", Some("Apache-2.0")),
            ("Eclipse Public License - v 2.0", Some("EPL-2.0")),
            ("Eclipse Public License v2.0", Some("EPL-2.0")),
            ("EPL 1.0", Some("EPL-1.0")),
            ("Eclipse Distribution License - v 1.0", Some("BSD-3-Clause")),
            ("Mozilla Public License, v. 2.0", Some("MPL-2.0")),
            ("MPL 1.1", Some("MPL-1.1")),
            ("CDDL 1.1", Some("CDDL-1.1")),
            ("CDDL", Some("CDDL-1.0")),
            ("The MIT License (MIT)", Some("MIT")),
            ("BSD 3-Clause License", Some("BSD-3-Clause")),
            ("The BSD 3-Clause License", Some("BSD-3-Clause")),
            ("New BSD License", Some("BSD-3-Clause")),
            ("Revised BSD License", Some("BSD-3-Clause")),
            ("Simplified BSD License", Some("BSD-2-Clause")),
            ("BSD 2-Clause", Some("BSD-2-Clause")),
            ("BSD Zero Clause", Some("0BSD")),
            ("GNU General Public License, version 2", Some("GPL-2.0")),
            ("GNU General Public License v3.0", Some("GPL-3.0")),
            (
                "GNU Lesser General Public License, version 2.1",
                Some("LGPL-2.1"),
            ),
            (
                "GNU Lesser General Public License v2.1 or later",
                Some("LGPL-2.1-or-later"),
            ),
            (
                "GNU Library General Public License, version 2",
                Some("LGPL-2.0"),
            ),
            (
                "GNU Library General Public License, version 2.1",
                Some("LGPL-2.1"),
            ),
            ("GNU Affero General Public License v3", Some("AGPL-3.0")),
            ("LGPL 2.1 with classpath exception", Some("LGPL-2.1")),
            ("GPL2 w/ CPE", Some("GPL-2.0 WITH Classpath-exception-2.0")),
            (
                "GNU General Public License, version 2 (GPL2), with the classpath exception",
                Some("GPL-2.0 WITH Classpath-exception-2.0"),
            ),
            (
                "CDDL + GPLv2 with classpath exception",
                Some("CDDL-1.1 OR GPL-2.0 WITH Classpath-exception-2.0"),
            ),
            (
                "CDDL/GPLv2+CE",
                Some("CDDL-1.1 OR GPL-2.0 WITH Classpath-exception-2.0"),
            ),
            (
                "CDDL 1.0 + GPLv2 with classpath exception",
                Some("CDDL-1.0 OR GPL-2.0 WITH Classpath-exception-2.0"),
            ),
            (
                "Dual license consisting of the CDDL v1.1 and GPL v2",
                Some("CDDL-1.1 OR GPL-2.0 WITH Classpath-exception-2.0"),
            ),
        ]);
    }

    #[test]
    fn test_cran_entries() {
        assert_stated(&[
            ("MIT + file LICENSE", Some("MIT")),
            ("MIT + file LICENCE", Some("MIT")),
            ("BSD_3_clause + file LICENSE", Some("BSD-3-Clause")),
            ("BSD_2_clause + file LICENSE", Some("BSD-2-Clause")),
            ("GPL (>= 2)", Some("GPL-2.0-or-later")),
            ("GPL (>= 3)", Some("GPL-3.0-or-later")),
            ("LGPL (>= 2.1)", Some("LGPL-2.1-or-later")),
            ("GPL-2", Some("GPL-2.0")),
            ("GPL-3", Some("GPL-3.0")),
            ("AGPL-3", Some("AGPL-3.0")),
            ("GPL-2 | GPL-3", Some("GPL-2.0 OR GPL-3.0")),
            ("Apache License (== 2.0)", Some("Apache-2.0")),
            ("Apache License (>= 2.0)", Some("Apache-2.0+")),
            ("CC0", Some("CC0-1.0")),
            ("CC BY 4.0", Some("CC-BY-4.0")),
            (
                "GPL (>= 2) | BSD_3_clause + file LICENSE",
                Some("GPL-2.0-or-later OR BSD-3-Clause"),
            ),
            // The file is one of the choices, or adds terms: neither has an id.
            ("GPL-2 | file LICENSE", None),
            ("GPL-3 + file LICENSE", None),
            ("file LICENSE", None),
            ("Unlimited", None),
            // "Newer than 2" has no SPDX spelling.
            ("GPL (> 2)", None),
        ]);
    }

    #[test]
    fn test_pypi_classifier_titles() {
        assert_stated(&[
            ("GNU General Public License v3 (GPLv3)", Some("GPL-3.0")),
            (
                "GNU General Public License v3 or later (GPLv3+)",
                Some("GPL-3.0-or-later"),
            ),
            (
                "GNU Lesser General Public License v2 or later (LGPLv2+)",
                Some("LGPL-2.0-or-later"),
            ),
            ("Mozilla Public License 2.0 (MPL 2.0)", Some("MPL-2.0")),
            ("ISC License (ISCL)", Some("ISC")),
            ("MIT No Attribution License (MIT-0)", Some("MIT-0")),
            ("The Unlicense (Unlicense)", Some("Unlicense")),
            ("Python Software Foundation License", Some("PSF-2.0")),
            ("zlib/libpng License", Some("Zlib")),
            (
                "CC0 1.0 Universal (CC0 1.0) Public Domain Dedication",
                Some("CC0-1.0"),
            ),
            ("Eclipse Public License 2.0 (EPL-2.0)", Some("EPL-2.0")),
            // Each of these names a family and leaves the version open.
            ("Apache Software License", None),
            ("BSD License", None),
            ("GNU Library or Lesser General Public License (LGPL)", None),
            ("Academic Free License (AFL)", None),
            ("Other/Proprietary License", None),
            ("Public Domain", None),
        ]);
    }

    #[test]
    fn test_choices_between_licenses() {
        assert_stated(&[
            ("MIT/Apache-2.0", Some("MIT OR Apache-2.0")),
            ("Apache 2.0 or MIT", Some("Apache-2.0 OR MIT")),
            ("MIT | Apache License 2.0", Some("MIT OR Apache-2.0")),
            // One alternative nothing can name leaves the whole choice as written.
            ("MIT or my own terms", None),
            // "and" could mean both or either.
            ("Apache License, Version 2.0 and MIT", None),
        ]);
    }

    #[test]
    fn test_wording_that_is_not_one_license_stays_unmapped() {
        assert_stated(&[
            ("", None),
            ("Unknown", None),
            ("No License", None),
            ("Unknown License", None),
            ("SEE LICENSE IN LICENSE.txt", None),
            ("GNU General Public License", None),
            ("GNU Lesser General Public License", None),
            ("GPL", None),
            ("BSD", None),
            ("BSD-style license", None),
            // A remark may change the terms, so it is not passed over.
            ("MIT (modified)", None),
            (
                "Similar to Apache License but with the acknowledgment clause removed",
                None,
            ),
            ("Apache License, Version 2.0, January 2004", None),
            // No such version.
            ("GNU General Public License v7", None),
            ("https://www.apache.org/licenses/LICENSE-2.0", None),
        ]);
        let body = format!(
            "MIT License\n\n{}",
            "Permission is hereby granted. ".repeat(20)
        );
        assert_eq!(stated_to_expression(&body), None);
    }

    #[test]
    fn test_unversioned_gnu_titles_name_their_family() {
        assert_eq!(
            unversioned_gnu_license("GNU General Public License"),
            Some("GPL-3.0")
        );
        assert_eq!(unversioned_gnu_license("GPL"), Some("GPL-3.0"));
        assert_eq!(
            unversioned_gnu_license("GNU Lesser General Public License"),
            Some("LGPL-3.0")
        );
        assert_eq!(
            unversioned_gnu_license("GNU Library or Lesser General Public License (LGPL)"),
            Some("LGPL-3.0")
        );
        assert_eq!(
            unversioned_gnu_license("GNU Affero General Public License"),
            Some("AGPL-3.0")
        );
        // A version makes it an id, which is `stated_to_expression`'s to answer.
        assert_eq!(
            unversioned_gnu_license("GNU General Public License v2"),
            None
        );
        // A choice that includes a permissive license is not copyleft.
        assert_eq!(unversioned_gnu_license("GPL or MIT"), None);
        assert_eq!(unversioned_gnu_license("Apache Software License"), None);
        assert_eq!(unversioned_gnu_license("MIT"), None);
    }

    #[test]
    fn test_cran_entries_name_a_license_beside_the_file() {
        for (stated, expected) in [
            ("GPL-3 | file LICENSE", Some("GPL-3.0")),
            ("GPL-2 | file LICENSE", Some("GPL-2.0")),
            ("GPL-3 + file LICENSE", Some("GPL-3.0")),
            ("GPL-3 + file LICENCE", Some("GPL-3.0")),
            ("AGPL-3 | file LICENSE", Some("AGPL-3.0")),
            ("LGPL (>= 2.1) + file LICENSE", Some("LGPL-2.1-or-later")),
            ("GPL + file LICENSE", Some("GPL-3.0")),
            ("GPL-2 | GPL-3 | file LICENSE", Some("GPL-2.0 OR GPL-3.0")),
            ("GPL-2 | MIT + file LICENSE", Some("GPL-2.0 OR MIT")),
            ("file LICENSE", None),
            ("GPL-3", None),
            ("GPL-3 | Unlimited | file LICENSE", None),
        ] {
            assert_eq!(
                named_beside_license_file(stated).as_deref(),
                expected,
                "{stated}"
            );
        }
    }

    #[test]
    fn test_base_id_drops_the_modifier() {
        assert_eq!(base_id("GPL-2.0-or-later"), "GPL-2.0");
        assert_eq!(base_id("GPL-2.0-only"), "GPL-2.0");
        assert_eq!(base_id("GPL-2.0+"), "GPL-2.0");
        assert_eq!(base_id("Apache-2.0+"), "Apache-2.0");
        assert_eq!(base_id("MIT"), "MIT");
    }
}
