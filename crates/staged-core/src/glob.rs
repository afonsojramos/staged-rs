use std::collections::HashMap;
use std::fmt;

/// Error returned when compiling a glob pattern fails.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum GlobError {
    /// The pattern was empty (or contained only leading `!` negation characters).
    EmptyPattern,
    /// A `[...]` character class was never closed.
    UnclosedBracket(String),
    /// An extglob `*(...)` / `!(...)` group was never closed.
    UnclosedParen(String),
    /// A `{...}` brace group was never closed.
    UnclosedBrace(String),
    /// Brace expansion exceeded the built-in alternative limit (`4096`).
    TooManyAlternatives(String),
    /// Nested extglobs or brace groups exceeded the maximum nesting depth (`32`).
    TooDeeplyNested(String),
    /// Double negation (`!!pattern`) in a pattern list where only a single leading `!` is allowed.
    InvalidNegation(String),
}

impl fmt::Display for GlobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPattern => f.write_str("empty glob pattern"),
            Self::UnclosedBracket(pattern) => {
                write!(f, "unclosed bracket `[` in glob pattern `{pattern}`")
            }
            Self::UnclosedParen(pattern) => {
                write!(f, "unclosed extglob `(` in glob pattern `{pattern}`")
            }
            Self::UnclosedBrace(pattern) => {
                write!(f, "unclosed brace `{{` in glob pattern `{pattern}`")
            }
            Self::TooManyAlternatives(pattern) => write!(
                f,
                "the braces in glob pattern `{pattern}` stand for more than {MAX_BRACE_EXPANSIONS} patterns"
            ),
            Self::TooDeeplyNested(pattern) => write!(
                f,
                "glob pattern `{pattern}` exceeds maximum nesting depth ({MAX_NESTING_DEPTH})"
            ),
            Self::InvalidNegation(pattern) => write!(
                f,
                "double negation `{pattern}` is not supported in a file pattern list; write one `!` to exclude"
            ),
        }
    }
}

impl std::error::Error for GlobError {}

/// A compiled picomatch-compatible glob pattern supporting:
/// - `*`, `**`, `?`, `[abc]`, `[a-z]`, `[!a-z]`, backslash escapes
/// - brace expansion `{a,b,c}` (including nested braces and `{1..5}` / `{a..z}` ranges)
/// - extglobs `!(a|b)`, `?(a|b)`, `*(a|b)`, `+(a|b)`, `@(a|b)`
/// - leading negation `!pattern`
/// - `lint-staged` defaults: `dot: true` and `matchBase: true` (patterns without `/` match basename)
#[derive(Debug, Clone)]
pub(crate) struct GlobPattern {
    negated: bool,
    branches: Vec<CompiledBranch>,
}

#[derive(Debug, Clone)]
struct CompiledBranch {
    match_base: bool,
    /// How many `../` the pattern starts with. No wildcard matches `..`, so a path needs as many.
    parents: usize,
    /// Allocation-free fast path classified at compile time, owning tokens only for fallback paths.
    fast: FastMatcher,
}

#[derive(Debug, Clone)]
enum FastMatcher {
    /// Exact string match (`package.json`, `src/index.ts`).
    Literal(String),
    /// `<prefix>*<suffix>` where `*` does not cross `/` (`*.ts`, `src/*.tsx`).
    SingleStar { prefix: String, suffix: String },
    /// `<prefix>**/<suffix>` (`**/package.json`, `src/**/index.ts`).
    PrefixGlobStarLiteral { prefix: String, suffix: String },
    /// `<prefix>**/*<suffix>` where `<suffix>` contains no `/` (`**/*.ts`, `src/**/*.tsx`).
    PrefixGlobStarSingleStar { prefix: String, suffix: String },
    /// `<prefix>/**` matching `<prefix>` itself or anything below `<prefix>/`.
    PrefixItselfOrBelow(String),
    /// Any other pattern without `ExtGlob` or `Group`: matched iteratively with zero allocations.
    Simple(Vec<Token>),
    /// Contains `ExtGlob` or `Group`: falls back to the memoized DP matcher.
    Complex(Vec<Token>),
}

impl FastMatcher {
    fn classify(tokens: Vec<Token>) -> Self {
        let has_complex = tokens.iter().enumerate().any(|(i, t)| match t {
            Token::ExtGlob { .. } | Token::Group(_) => true,
            Token::GlobStar => {
                !(i + 1 == tokens.len()
                    || (i + 2 == tokens.len() && matches!(tokens[i + 1], Token::ItselfOrBelow)))
            }
            _ => false,
        });
        if has_complex {
            return Self::Complex(tokens);
        }

        // Prefix of pure literals at the start of `tokens`.
        let prefix_len = tokens
            .iter()
            .take_while(|t| matches!(t, Token::Literal(_)))
            .count();
        let collect_literals = |slice: &[Token]| -> Option<String> {
            let mut s = String::with_capacity(slice.len());
            for tok in slice {
                match tok {
                    Token::Literal(c) => s.push(*c),
                    _ => return None,
                }
            }
            Some(s)
        };

        if prefix_len == tokens.len() {
            return Self::Literal(collect_literals(&tokens).unwrap());
        }

        let rest = &tokens[prefix_len..];
        let prefix = collect_literals(&tokens[..prefix_len]).unwrap();

        match rest {
            [Token::Star, tail @ ..] => {
                if let Some(suffix) = collect_literals(tail) {
                    return Self::SingleStar { prefix, suffix };
                }
            }
            [Token::ItselfOrBelow] => {
                return Self::PrefixItselfOrBelow(prefix);
            }
            [Token::GlobStarSlash, Token::Star, tail @ ..] => {
                if let Some(suffix) = collect_literals(tail)
                    && !suffix.contains('/')
                {
                    return Self::PrefixGlobStarSingleStar { prefix, suffix };
                }
            }
            [Token::GlobStarSlash, tail @ ..] if !tail.is_empty() => {
                if let Some(suffix) = collect_literals(tail) {
                    return Self::PrefixGlobStarLiteral { prefix, suffix };
                }
            }
            _ => {}
        }

        Self::Simple(tokens)
    }

    fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Literal(expected) => text == expected,
            Self::SingleStar { prefix, suffix } => {
                text.len() >= prefix.len() + suffix.len()
                    && text.starts_with(prefix.as_str())
                    && text.ends_with(suffix.as_str())
                    && !text[prefix.len()..text.len() - suffix.len()].contains('/')
            }
            Self::PrefixGlobStarLiteral { prefix, suffix } => {
                let Some(rest) = text.strip_prefix(prefix.as_str()) else {
                    return false;
                };
                rest == suffix
                    || (rest.len() > suffix.len()
                        && rest.ends_with(suffix.as_str())
                        && rest.as_bytes()[rest.len() - suffix.len() - 1] == b'/')
            }
            Self::PrefixGlobStarSingleStar { prefix, suffix } => text
                .strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.ends_with(suffix.as_str())),
            Self::PrefixItselfOrBelow(prefix) => text
                .strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/')),
            Self::Simple(tokens) => match_simple(tokens, text),
            Self::Complex(tokens) => match_tokens(tokens, text),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtGlobKind {
    Not,        // !(...)
    ZeroOrOne,  // ?(...)
    ZeroOrMore, // *(...)
    OneOrMore,  // +(...)
    ExactlyOne, // @(...)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PosixClass {
    Alnum,
    Alpha,
    Ascii,
    Blank,
    Cntrl,
    Digit,
    Graph,
    Lower,
    Print,
    Punct,
    Space,
    Upper,
    Word,
    Xdigit,
}

impl PosixClass {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "alnum" => Some(Self::Alnum),
            "alpha" => Some(Self::Alpha),
            "ascii" => Some(Self::Ascii),
            "blank" => Some(Self::Blank),
            "cntrl" => Some(Self::Cntrl),
            "digit" => Some(Self::Digit),
            "graph" => Some(Self::Graph),
            "lower" => Some(Self::Lower),
            "print" => Some(Self::Print),
            "punct" => Some(Self::Punct),
            "space" => Some(Self::Space),
            "upper" => Some(Self::Upper),
            "word" => Some(Self::Word),
            "xdigit" => Some(Self::Xdigit),
            _ => None,
        }
    }

    fn matches(self, ch: char) -> bool {
        match self {
            Self::Alnum => ch.is_ascii_alphanumeric(),
            Self::Alpha => ch.is_ascii_alphabetic(),
            Self::Ascii => ch.is_ascii(),
            Self::Blank => matches!(ch, ' ' | '\t'),
            Self::Cntrl => ch.is_ascii_control(),
            Self::Digit => ch.is_ascii_digit(),
            Self::Graph => ch.is_ascii_graphic(),
            Self::Lower => ch.is_ascii_lowercase(),
            Self::Print => ch.is_ascii_graphic() || ch == ' ',
            Self::Punct => ch.is_ascii_punctuation(),
            Self::Space => ch.is_ascii_whitespace() || ch == '\x0b',
            Self::Upper => ch.is_ascii_uppercase(),
            Self::Word => ch.is_ascii_alphanumeric() || ch == '_',
            Self::Xdigit => ch.is_ascii_hexdigit(),
        }
    }
}

#[derive(Debug, Clone)]
enum ClassItem {
    Single(char),
    Range(char, char),
    Posix(PosixClass),
}

#[derive(Debug, Clone)]
enum Token {
    Literal(char),
    AnyChar,
    Star,
    /// `**` matching zero or more characters including `/`.
    GlobStar,
    /// `**/` matching zero or more complete path segments (so `**/a` matches both `a` and `x/a`).
    GlobStarSlash,
    /// `/**` at the end: nothing more, or a `/` and anything after it.
    ItselfOrBelow,
    CharClass {
        negated: bool,
        items: Vec<ClassItem>,
    },
    ExtGlob {
        kind: ExtGlobKind,
        alts: Vec<Vec<Token>>,
        allows_slash: bool,
    },
    /// Nested `{a,b}` inside an extglob.
    Group(Vec<Vec<Token>>),
}

impl GlobPattern {
    pub(crate) fn compile(pattern: &str) -> Result<Self, GlobError> {
        if pattern.is_empty() {
            return Err(GlobError::EmptyPattern);
        }

        // Peel leading `!` negation (but NOT `!(...)`, which is an extglob).
        let mut negated = false;
        let mut rest = pattern;
        while let Some(after) = rest.strip_prefix('!') {
            if after.starts_with('(') {
                break;
            }
            negated = !negated;
            rest = after;
        }

        if rest.is_empty() {
            return Err(GlobError::EmptyPattern);
        }

        // lint-staged looks at the whole pattern: in `{*.ts,src/*.js}`, `*.ts` only matches at the top.
        let match_base = !contains_unescaped_slash(rest);
        let ends_in_braces = strip_globstar_end(rest).is_some_and(|start| start.ends_with('}'));
        // Expand top-level `{a,b}` (outside extglob parens) into independent branches.
        let expanded = expand_top_level_braces(rest)?;
        let mut branches = Vec::with_capacity(expanded.len());
        for raw_branch in expanded {
            let (parents, tokens) = parse_branch_tokens(&raw_branch, ends_in_braces)?;
            let fast = FastMatcher::classify(tokens);
            branches.push(CompiledBranch {
                match_base,
                parents,
                fast,
            });
        }

        Ok(Self { negated, branches })
    }

    /// Match a forward-slash normalized path against this pattern.
    pub(crate) fn is_match(&self, path: &str) -> bool {
        let normalized = path.strip_prefix("./").unwrap_or(path);
        let basename = normalized.rsplit('/').next().unwrap_or(normalized);
        let (parents, below) = split_parents(normalized);

        let matched = self.branches.iter().any(|branch| {
            if branch.match_base {
                branch.fast.is_match(basename)
            } else {
                branch.parents == parents && branch.fast.is_match(below)
            }
        });

        if self.negated { !matched } else { matched }
    }
}

/// How many `../` a path starts with, and what follows them.
fn split_parents(path: &str) -> (usize, &str) {
    let mut below = path;
    while let Some(rest) = below.strip_prefix("../") {
        below = rest;
    }
    ((path.len() - below.len()) / "../".len(), below)
}

fn parse_branch_tokens(
    raw_branch: &str,
    ends_in_braces: bool,
) -> Result<(usize, Vec<Token>), GlobError> {
    let normalized = raw_branch.strip_prefix("./").unwrap_or(raw_branch);
    let (parents, normalized) = split_parents(normalized);
    // As in picomatch, `src/**` matches `src` itself, which can be a file, and `s*/**` does not.
    let itself =
        strip_globstar_end(normalized).filter(|start| ends_in_braces || !ends_in_star(start));
    let tokens = match itself {
        Some(start) => {
            let mut tokens = parse_tokens(start, raw_branch)?;
            tokens.push(Token::ItselfOrBelow);
            tokens
        }
        None => parse_tokens(normalized, raw_branch)?,
    };
    Ok((parents, tokens))
}

/// What comes before `/**` at the end of the pattern. More of them mean the same as one.
fn strip_globstar_end(pattern: &str) -> Option<&str> {
    let mut start = pattern.strip_suffix("/**")?;
    while let Some(shorter) = start.strip_suffix("/**") {
        start = shorter;
    }
    (!start.is_empty()).then_some(start)
}

/// Whether the last character is a `*` with its special meaning.
fn ends_in_star(pattern: &str) -> bool {
    let Some(start) = pattern.strip_suffix('*') else {
        return false;
    };
    let escapes = start.chars().rev().take_while(|&c| c == '\\').count();
    escapes % 2 == 0
}

fn contains_unescaped_slash(s: &str) -> bool {
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '/' {
            return true;
        }
    }
    false
}

const MAX_BRACE_EXPANSIONS: usize = 4096;
const MAX_NESTING_DEPTH: usize = 32;

/// Expand brace groups `{a,b}` that occur at paren-depth 0.
/// Braces inside extglob parentheses `!(*.{ts,tsx})` are preserved for the token parser so
/// they stay scoped inside the extglob instead of turning into a top-level OR.
fn expand_top_level_braces(pattern: &str) -> Result<Vec<String>, GlobError> {
    let mut out = Vec::new();
    match expand_top_level_braces_bounded(pattern, 0, &mut out) {
        // Name the whole pattern, not the part that was one too many.
        Err(GlobError::TooManyAlternatives(_)) => {
            Err(GlobError::TooManyAlternatives(pattern.to_owned()))
        }
        Err(GlobError::TooDeeplyNested(_)) => Err(GlobError::TooDeeplyNested(pattern.to_owned())),
        result => result.map(|()| out),
    }
}

/// If `chars[i..]` starts with a valid POSIX character class atom (`[:alpha:]`, etc.),
/// return `(class, next_index_after_closing_bracket)`.
fn parse_posix_class(chars: &[char], i: usize) -> Option<(PosixClass, usize)> {
    if i + 4 >= chars.len() || chars[i] != '[' || chars[i + 1] != ':' {
        return None;
    }
    let rel_end = chars[i + 2..].windows(2).position(|w| w == [':', ']'])?;
    let name: String = chars[i + 2..i + 2 + rel_end].iter().collect();
    let class = PosixClass::from_name(&name)?;
    Some((class, i + 2 + rel_end + 2))
}

fn expand_top_level_braces_bounded(
    pattern: &str,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<(), GlobError> {
    if depth > MAX_NESTING_DEPTH {
        return Err(GlobError::TooDeeplyNested(pattern.to_owned()));
    }
    if out.len() >= MAX_BRACE_EXPANSIONS {
        return Err(GlobError::TooManyAlternatives(pattern.to_owned()));
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut paren_depth = 0usize;
    let mut bracket = false;
    let mut bracket_first = false;
    let mut escaped = false;

    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == '\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if bracket {
            if let Some((_, next_i)) = parse_posix_class(&chars, i) {
                bracket_first = false;
                i = next_i;
                continue;
            }
            if c == ']' && !bracket_first {
                bracket = false;
            } else {
                bracket_first = false;
            }
            i += 1;
            continue;
        }
        match c {
            '[' => {
                bracket = true;
                bracket_first = true;
                if i + 1 < chars.len() && (chars[i + 1] == '!' || chars[i + 1] == '^') {
                    i += 1;
                }
            }
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '{' if paren_depth == 0 => {
                if let Some((close_idx, parts)) = find_brace_group(&chars, i)? {
                    let prefix: String = chars[..i].iter().collect();
                    let suffix: String = chars[close_idx + 1..].iter().collect();
                    for part in parts {
                        let combined = format!("{prefix}{part}{suffix}");
                        expand_top_level_braces_bounded(&combined, depth + 1, out)?;
                    }
                    return Ok(());
                }
            }
            _ => {}
        }
        i += 1;
    }

    out.push(pattern.to_owned());
    Ok(())
}

/// Find the matching `}` for `{` at `start`. Returns `Ok(None)` if the brace contains no `,`
/// and no valid `..` range (so literal `{foo}` is left intact).
fn find_brace_group(
    chars: &[char],
    start: usize,
) -> Result<Option<(usize, Vec<String>)>, GlobError> {
    let mut depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket = false;
    let mut bracket_first = false;
    let mut escaped = false;
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut has_comma = false;

    let mut i = start + 1;
    while i < chars.len() {
        let c = chars[i];
        if escaped {
            cur.push('\\');
            cur.push(c);
            escaped = false;
            i += 1;
            continue;
        }
        if c == '\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if bracket {
            if let Some((_, next_i)) = parse_posix_class(chars, i) {
                cur.extend(&chars[i..next_i]);
                bracket_first = false;
                i = next_i;
                continue;
            }
            cur.push(c);
            if c == ']' && !bracket_first {
                bracket = false;
            } else {
                bracket_first = false;
            }
            i += 1;
            continue;
        }
        match c {
            '[' => {
                bracket = true;
                bracket_first = true;
                cur.push(c);
                if i + 1 < chars.len() && (chars[i + 1] == '!' || chars[i + 1] == '^') {
                    i += 1;
                    cur.push(chars[i]);
                }
            }
            '(' => {
                paren_depth += 1;
                cur.push(c);
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                cur.push(c);
            }
            '{' => {
                depth += 1;
                cur.push(c);
            }
            ',' if depth == 0 && paren_depth == 0 => {
                has_comma = true;
                parts.push(std::mem::take(&mut cur));
            }
            '}' => {
                if depth == 0 {
                    parts.push(cur);
                    if has_comma {
                        return Ok(Some((i, parts)));
                    }
                    if let Some(range) = expand_range(&parts[0]) {
                        return Ok(Some((i, range)));
                    }
                    return Ok(None);
                }
                depth -= 1;
                cur.push(c);
            }
            _ => cur.push(c),
        }
        i += 1;
    }

    Err(GlobError::UnclosedBrace(chars.iter().collect()))
}

fn expand_range(spec: &str) -> Option<Vec<String>> {
    let (lhs, rhs) = spec.split_once("..")?;
    if rhs.contains("..") {
        return None;
    }
    if let (Ok(a), Ok(b)) = (lhs.parse::<i32>(), rhs.parse::<i32>()) {
        if a.abs_diff(b) > 1024 {
            return None;
        }
        let iter: Vec<i32> = if a <= b {
            (a..=b).collect()
        } else {
            (b..=a).rev().collect()
        };
        return Some(iter.into_iter().map(|n| n.to_string()).collect());
    }
    if lhs.chars().count() == 1 && rhs.chars().count() == 1 {
        let a = lhs.chars().next()?;
        let b = rhs.chars().next()?;
        let same_case_alpha = (a.is_ascii_lowercase() && b.is_ascii_lowercase())
            || (a.is_ascii_uppercase() && b.is_ascii_uppercase());
        if same_case_alpha {
            let mut out = Vec::new();
            if a <= b {
                for c in a..=b {
                    out.push(c.to_string());
                }
            } else {
                for c in (b..=a).rev() {
                    out.push(c.to_string());
                }
            }
            return Some(out);
        }
    }
    None
}

fn parse_tokens(input: &str, full_pattern: &str) -> Result<Vec<Token>, GlobError> {
    parse_tokens_with_depth(input, full_pattern, 0)
}

fn parse_tokens_with_depth(
    input: &str,
    full_pattern: &str,
    depth: usize,
) -> Result<Vec<Token>, GlobError> {
    if depth > MAX_NESTING_DEPTH {
        return Err(GlobError::TooDeeplyNested(full_pattern.to_owned()));
    }
    let chars: Vec<char> = input.chars().collect();
    let (tokens, _) = parse_seq(&chars, 0, None, full_pattern, depth)?;
    Ok(tokens)
}

fn parse_seq(
    chars: &[char],
    mut i: usize,
    stop_char: Option<char>,
    full_pattern: &str,
    depth: usize,
) -> Result<(Vec<Token>, usize), GlobError> {
    if depth > MAX_NESTING_DEPTH {
        return Err(GlobError::TooDeeplyNested(full_pattern.to_owned()));
    }
    let mut tokens = Vec::new();
    // Track literal nested parentheses (such as `!(src/app/(auth)/login.tsx)`) so their closing
    // `)` does not prematurely terminate an enclosing extglob.
    let mut literal_paren_depth = 0usize;

    while i < chars.len() {
        let c = chars[i];
        if let Some(stop) = stop_char
            && literal_paren_depth == 0
            && (c == stop || (c == '|' && stop == ')'))
        {
            break;
        }

        if c == '\\' {
            if i + 1 < chars.len() {
                tokens.push(Token::Literal(chars[i + 1]));
                i += 2;
            } else {
                tokens.push(Token::Literal('\\'));
                i += 1;
            }
            continue;
        }

        // Extglob: !(..), ?(..), *(..), +(..), @(..)
        if i + 1 < chars.len() && chars[i + 1] == '(' {
            let kind = match c {
                '!' => Some(ExtGlobKind::Not),
                '?' => Some(ExtGlobKind::ZeroOrOne),
                '*' => Some(ExtGlobKind::ZeroOrMore),
                '+' => Some(ExtGlobKind::OneOrMore),
                '@' => Some(ExtGlobKind::ExactlyOne),
                _ => None,
            };
            if let Some(kind) = kind {
                let (alts, next_i) = parse_extglob_alts(chars, i + 2, full_pattern, depth + 1)?;
                let allows_slash = alts.iter().any(|alt| tokens_may_match_slash(alt));
                tokens.push(Token::ExtGlob {
                    kind,
                    alts,
                    allows_slash,
                });
                i = next_i;
                continue;
            }
        }

        // Nested brace group inside an extglob (e.g. `!(*.{ts,tsx})`).
        if c == '{'
            && let Some((close_idx, parts)) = find_brace_group(chars, i)?
        {
            let mut alts = Vec::with_capacity(parts.len());
            for part in parts {
                alts.push(parse_tokens_with_depth(&part, full_pattern, depth + 1)?);
            }
            tokens.push(Token::Group(alts));
            i = close_idx + 1;
            continue;
        }

        match c {
            '(' => {
                if stop_char == Some(')') {
                    literal_paren_depth += 1;
                }
                tokens.push(Token::Literal('('));
                i += 1;
            }
            ')' => {
                literal_paren_depth = literal_paren_depth.saturating_sub(1);
                tokens.push(Token::Literal(')'));
                i += 1;
            }
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    let at_segment_start = tokens.is_empty()
                        || matches!(
                            tokens.last(),
                            Some(Token::Literal('/') | Token::GlobStarSlash)
                        );
                    // Collapse consecutive `*`.
                    while i < chars.len() && chars[i] == '*' {
                        i += 1;
                    }
                    let at_segment_end = i == chars.len()
                        || (stop_char.is_some()
                            && literal_paren_depth == 0
                            && (Some(chars[i]) == stop_char
                                || (chars[i] == '|' && stop_char == Some(')'))));
                    if at_segment_start && i < chars.len() && chars[i] == '/' {
                        i += 1;
                        tokens.push(Token::GlobStarSlash);
                    } else if at_segment_start && at_segment_end {
                        tokens.push(Token::GlobStar);
                    } else if !matches!(tokens.last(), Some(Token::Star)) {
                        // Picomatch semantics: `**` embedded inside a segment (`a**b`, `a**/b`)
                        // matches only within that single path segment, like `*`.
                        tokens.push(Token::Star);
                    }
                } else {
                    if !matches!(tokens.last(), Some(Token::Star)) {
                        tokens.push(Token::Star);
                    }
                    i += 1;
                }
            }
            '?' => {
                tokens.push(Token::AnyChar);
                i += 1;
            }
            '[' => {
                let (tok, next_i) = parse_char_class(chars, i + 1, full_pattern)?;
                tokens.push(tok);
                i = next_i;
            }
            _ => {
                tokens.push(Token::Literal(c));
                i += 1;
            }
        }
    }

    Ok((tokens, i))
}

fn parse_extglob_alts(
    chars: &[char],
    mut i: usize,
    full_pattern: &str,
    depth: usize,
) -> Result<(Vec<Vec<Token>>, usize), GlobError> {
    if depth > MAX_NESTING_DEPTH {
        return Err(GlobError::TooDeeplyNested(full_pattern.to_owned()));
    }
    let mut alts = Vec::new();
    loop {
        let (alt, next_i) = parse_seq(chars, i, Some(')'), full_pattern, depth)?;
        alts.push(alt);
        if next_i >= chars.len() {
            return Err(GlobError::UnclosedParen(full_pattern.to_owned()));
        }
        if chars[next_i] == '|' {
            i = next_i + 1;
            continue;
        }
        debug_assert_eq!(chars[next_i], ')');
        return Ok((alts, next_i + 1));
    }
}

fn parse_char_class(
    chars: &[char],
    mut i: usize,
    full_pattern: &str,
) -> Result<(Token, usize), GlobError> {
    if i >= chars.len() {
        return Err(GlobError::UnclosedBracket(full_pattern.to_owned()));
    }
    let negated = if chars[i] == '!' || chars[i] == '^' {
        i += 1;
        true
    } else {
        false
    };

    let mut items = Vec::new();
    let mut first = true;
    while i < chars.len() {
        if chars[i] == ']' && !first {
            return Ok((Token::CharClass { negated, items }, i + 1));
        }
        first = false;
        // POSIX character class `[:alpha:]`, `[:digit:]`, etc.
        if let Some((class, next_i)) = parse_posix_class(chars, i) {
            items.push(ClassItem::Posix(class));
            i = next_i;
            continue;
        }
        let ch = if chars[i] == '\\' && i + 1 < chars.len() {
            i += 1;
            chars[i]
        } else {
            chars[i]
        };
        if i + 2 < chars.len()
            && chars[i + 1] == '-'
            && chars[i + 2] != ']'
            && parse_posix_class(chars, i + 2).is_none()
        {
            let end = if chars[i + 2] == '\\' && i + 3 < chars.len() {
                i += 3;
                chars[i]
            } else {
                i += 2;
                chars[i]
            };
            items.push(ClassItem::Range(ch, end));
        } else {
            items.push(ClassItem::Single(ch));
        }
        i += 1;
    }

    Err(GlobError::UnclosedBracket(full_pattern.to_owned()))
}

fn tokens_may_match_slash(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| match t {
        Token::Literal('/') | Token::GlobStar | Token::GlobStarSlash => true,
        Token::ExtGlob { allows_slash, .. } => *allows_slash,
        Token::Group(alts) => alts.iter().any(|a| tokens_may_match_slash(a)),
        _ => false,
    })
}

/// Allocation-free iterative matcher for branches without `ExtGlob` or `Group`.
///
/// Uses two-level backtracking: one checkpoint for the active segment's `*` (which never crosses
/// `/`), and one checkpoint for the most recent `**/`. Because `Literal('/')` fixes the segment
/// boundary and a later `**/` subsumes any earlier `**/`, two checkpoints are exact and run in
/// polynomial worst-case time with zero heap allocations.
fn match_simple(tokens: &[Token], text: &str) -> bool {
    let mut ti = 0usize;
    let mut bi = 0usize;
    let mut gs: Option<(usize, usize)> = None;
    let mut st: Option<(usize, usize)> = None;

    loop {
        if ti < tokens.len() {
            match &tokens[ti] {
                Token::Literal(expected) => {
                    if let Some(ch) = text[bi..].chars().next()
                        && ch == *expected
                    {
                        ti += 1;
                        bi += ch.len_utf8();
                        if ch == '/' {
                            st = None;
                        }
                        continue;
                    }
                }
                Token::AnyChar => {
                    if let Some(ch) = text[bi..].chars().next()
                        && ch != '/'
                    {
                        ti += 1;
                        bi += ch.len_utf8();
                        continue;
                    }
                }
                Token::CharClass { negated, items } => {
                    if let Some(ch) = text[bi..].chars().next()
                        && ch != '/'
                    {
                        let in_set = items.iter().any(|item| match *item {
                            ClassItem::Single(c) => ch == c,
                            ClassItem::Range(a, b) => ch >= a && ch <= b,
                            ClassItem::Posix(class) => class.matches(ch),
                        });
                        if *negated != in_set {
                            ti += 1;
                            bi += ch.len_utf8();
                            continue;
                        }
                    }
                }
                Token::Star => {
                    ti += 1;
                    st = Some((ti, bi));
                    continue;
                }
                Token::GlobStar => {
                    // `FastMatcher::classify` only routes `GlobStar` here when it is the final
                    // token or followed only by a trailing `ItselfOrBelow` (e.g. `{**,src}/**`),
                    // both of which match any remaining path.
                    return true;
                }
                Token::ItselfOrBelow => {
                    if bi == text.len() || text.as_bytes()[bi] == b'/' {
                        return true;
                    }
                }
                Token::GlobStarSlash => {
                    ti += 1;
                    st = None;
                    gs = Some((ti, bi));
                    continue;
                }
                Token::ExtGlob { .. } | Token::Group(_) => {
                    unreachable!("match_simple only handles non-extglob branches")
                }
            }
        } else if bi == text.len() {
            return true;
        }

        if let Some((star_ti, star_bi)) = st
            && let Some(ch) = text[star_bi..].chars().next()
            && ch != '/'
        {
            let next_bi = star_bi + ch.len_utf8();
            st = Some((star_ti, next_bi));
            ti = star_ti;
            bi = next_bi;
            continue;
        }

        if let Some((gs_ti, gs_bi)) = gs
            && let Some(rel_slash) = text.as_bytes()[gs_bi..].iter().position(|&b| b == b'/')
        {
            let next_bi = gs_bi + rel_slash + 1;
            gs = Some((gs_ti, next_bi));
            st = None;
            ti = gs_ti;
            bi = next_bi;
            continue;
        }

        return false;
    }
}

/// Shared cache of `(alt_slice_ptr, abs_start, abs_end) -> bool` across all nested extglob and
/// brace group sub-evaluations in a single [`match_tokens`] call, keeping nested extglob matching
/// polynomial instead of exponential.
type SliceMemo = HashMap<(usize, usize, usize), bool>;

/// Tracks visited `(ti, ci)` states in [`match_tokens_iterative`], using a flat dense table for
/// small state spaces and a sparse set for large ones so a mismatched prefix allocates O(1).
enum VisitedStates {
    Dense { cols: usize, bits: Vec<bool> },
    Sparse(std::collections::HashSet<(usize, usize)>),
}

impl VisitedStates {
    const DENSE_LIMIT: usize = 16_384;

    fn new(rows: usize, cols: usize) -> Self {
        match rows.checked_mul(cols) {
            Some(total) if total <= Self::DENSE_LIMIT => Self::Dense {
                cols,
                bits: vec![false; total],
            },
            _ => Self::Sparse(std::collections::HashSet::new()),
        }
    }

    fn contains(&self, ti: usize, ci: usize) -> bool {
        match self {
            Self::Dense { cols, bits } => bits[ti * *cols + ci],
            Self::Sparse(set) => set.contains(&(ti, ci)),
        }
    }

    fn insert(&mut self, ti: usize, ci: usize) -> bool {
        match self {
            Self::Dense { cols, bits } => {
                let slot = &mut bits[ti * *cols + ci];
                if *slot {
                    false
                } else {
                    *slot = true;
                    true
                }
            }
            Self::Sparse(set) => set.insert((ti, ci)),
        }
    }
}

fn match_tokens(tokens: &[Token], text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut slice_memo = SliceMemo::new();
    match_tokens_iterative(tokens, &chars, 0, &mut slice_memo, &mut 0)
}

/// Forward reachability-guided iterative matcher over `(ti, ci)` using an explicit work list.
///
/// Only states reachable from `(0, 0)` are ever expanded (so a mismatched prefix stops in O(1)
/// without evaluating trailing extglob/group alternatives), and long flat sequences of optional
/// tokens consume O(1) call-stack frames. Nested extglob/group alternatives recurse only across
/// nesting depth, which is bounded by [`MAX_NESTING_DEPTH`].
fn match_tokens_iterative(
    tokens: &[Token],
    chars: &[char],
    base: usize,
    slice_memo: &mut SliceMemo,
    visited_count: &mut usize,
) -> bool {
    let n = tokens.len();
    let m = chars.len();
    let mut visited = VisitedStates::new(n + 1, m + 1);
    let mut stack = vec![(0usize, 0usize)];
    visited.insert(0, 0);

    let push =
        |stack: &mut Vec<(usize, usize)>, visited: &mut VisitedStates, ti: usize, ci: usize| {
            if visited.insert(ti, ci) {
                stack.push((ti, ci));
            }
        };

    while let Some((ti, ci)) = stack.pop() {
        *visited_count += 1;
        if ti == n {
            if ci == m {
                return true;
            }
            continue;
        }
        match &tokens[ti] {
            Token::Literal(expected) => {
                if ci < m && chars[ci] == *expected {
                    push(&mut stack, &mut visited, ti + 1, ci + 1);
                }
            }
            Token::AnyChar => {
                if ci < m && chars[ci] != '/' {
                    push(&mut stack, &mut visited, ti + 1, ci + 1);
                }
            }
            Token::CharClass { negated, items } => {
                if ci < m && chars[ci] != '/' {
                    let ch = chars[ci];
                    let in_set = items.iter().any(|item| match *item {
                        ClassItem::Single(c) => ch == c,
                        ClassItem::Range(a, b) => ch >= a && ch <= b,
                        ClassItem::Posix(class) => class.matches(ch),
                    });
                    if *negated != in_set {
                        push(&mut stack, &mut visited, ti + 1, ci + 1);
                    }
                }
            }
            Token::Star => {
                if ci < m && chars[ci] != '/' {
                    push(&mut stack, &mut visited, ti, ci + 1);
                }
                push(&mut stack, &mut visited, ti + 1, ci);
            }
            Token::GlobStar => {
                if ci < m {
                    push(&mut stack, &mut visited, ti, ci + 1);
                }
                push(&mut stack, &mut visited, ti + 1, ci);
            }
            // Always the last token.
            Token::ItselfOrBelow => {
                if ci == m || chars[ci] == '/' {
                    return true;
                }
            }
            Token::GlobStarSlash => {
                push(&mut stack, &mut visited, ti + 1, ci);
                for (off, &ch) in chars[ci..].iter().enumerate() {
                    if ch == '/' {
                        push(&mut stack, &mut visited, ti + 1, ci + off + 1);
                    }
                }
            }
            Token::Group(alts) => {
                for end in ci..=m {
                    if !visited.contains(ti + 1, end)
                        && alts.iter().any(|alt| {
                            match_slice(alt, chars, base, ci, end, slice_memo, visited_count)
                        })
                    {
                        push(&mut stack, &mut visited, ti + 1, end);
                    }
                }
            }
            Token::ExtGlob {
                kind,
                alts,
                allows_slash,
            } => {
                let limit = if *allows_slash {
                    m
                } else {
                    chars[ci..]
                        .iter()
                        .position(|&c| c == '/')
                        .map_or(m, |off| ci + off)
                };
                match kind {
                    ExtGlobKind::ExactlyOne => {
                        for end in ci..=limit {
                            if !visited.contains(ti + 1, end)
                                && alts.iter().any(|alt| {
                                    match_slice(
                                        alt,
                                        chars,
                                        base,
                                        ci,
                                        end,
                                        slice_memo,
                                        visited_count,
                                    )
                                })
                            {
                                push(&mut stack, &mut visited, ti + 1, end);
                            }
                        }
                    }
                    ExtGlobKind::ZeroOrOne => {
                        push(&mut stack, &mut visited, ti + 1, ci);
                        for end in (ci + 1)..=limit {
                            if !visited.contains(ti + 1, end)
                                && alts.iter().any(|alt| {
                                    match_slice(
                                        alt,
                                        chars,
                                        base,
                                        ci,
                                        end,
                                        slice_memo,
                                        visited_count,
                                    )
                                })
                            {
                                push(&mut stack, &mut visited, ti + 1, end);
                            }
                        }
                    }
                    ExtGlobKind::ZeroOrMore => {
                        push(&mut stack, &mut visited, ti + 1, ci);
                        for end in (ci + 1)..=limit {
                            if !visited.contains(ti, end)
                                && alts.iter().any(|alt| {
                                    match_slice(
                                        alt,
                                        chars,
                                        base,
                                        ci,
                                        end,
                                        slice_memo,
                                        visited_count,
                                    )
                                })
                            {
                                push(&mut stack, &mut visited, ti, end);
                            }
                        }
                    }
                    ExtGlobKind::OneOrMore => {
                        if !visited.contains(ti + 1, ci)
                            && alts.iter().any(|alt| {
                                match_slice(alt, chars, base, ci, ci, slice_memo, visited_count)
                            })
                        {
                            push(&mut stack, &mut visited, ti + 1, ci);
                        }
                        for end in (ci + 1)..=limit {
                            if (!visited.contains(ti + 1, end) || !visited.contains(ti, end))
                                && alts.iter().any(|alt| {
                                    match_slice(
                                        alt,
                                        chars,
                                        base,
                                        ci,
                                        end,
                                        slice_memo,
                                        visited_count,
                                    )
                                })
                            {
                                push(&mut stack, &mut visited, ti + 1, end);
                                push(&mut stack, &mut visited, ti, end);
                            }
                        }
                    }
                    ExtGlobKind::Not => {
                        for end in ci..=limit {
                            if !visited.contains(ti + 1, end)
                                && !alts.iter().any(|alt| {
                                    match_slice(
                                        alt,
                                        chars,
                                        base,
                                        ci,
                                        end,
                                        slice_memo,
                                        visited_count,
                                    )
                                })
                            {
                                push(&mut stack, &mut visited, ti + 1, end);
                            }
                        }
                    }
                }
            }
        }
    }

    false
}

fn match_slice(
    tokens: &[Token],
    chars: &[char],
    base: usize,
    start: usize,
    end: usize,
    slice_memo: &mut SliceMemo,
    visited_count: &mut usize,
) -> bool {
    if tokens.is_empty() {
        return start == end;
    }
    let key = (tokens.as_ptr() as usize, base + start, base + end);
    if let Some(&cached) = slice_memo.get(&key) {
        return cached;
    }
    let result = match_tokens_iterative(
        tokens,
        &chars[start..end],
        base + start,
        slice_memo,
        visited_count,
    );
    slice_memo.insert(key, result);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basename_vs_path_matching() {
        let p = GlobPattern::compile("*.ts").unwrap();
        assert!(p.is_match("foo.ts"));
        assert!(p.is_match("src/deep/foo.ts"));
        assert!(p.is_match(".hidden.ts"));
        assert!(!p.is_match("src/foo.js"));

        let rooted = GlobPattern::compile("src/*.ts").unwrap();
        assert!(rooted.is_match("src/foo.ts"));
        assert!(!rooted.is_match("src/nested/foo.ts"));
        assert!(!rooted.is_match("foo.ts"));

        let dot_slash = GlobPattern::compile("./*.ts").unwrap();
        assert!(dot_slash.is_match("foo.ts"));
        assert!(!dot_slash.is_match("src/foo.ts"));
    }

    #[test]
    fn globstar_matching() {
        let p = GlobPattern::compile("src/**/*.ts").unwrap();
        assert!(p.is_match("src/foo.ts"));
        assert!(p.is_match("src/a/b/foo.ts"));
        assert!(!p.is_match("other/foo.ts"));

        let leading = GlobPattern::compile("**/*.md").unwrap();
        assert!(leading.is_match("README.md"));
        assert!(leading.is_match("docs/guide/intro.md"));
    }

    #[test]
    fn brace_expansion_and_mixed_branches() {
        let p = GlobPattern::compile("*.{ts,tsx,js}").unwrap();
        assert!(p.is_match("src/app.tsx"));
        assert!(p.is_match("index.js"));
        assert!(!p.is_match("style.css"));

        // With a slash anywhere, nothing matches by name only.
        let mixed = GlobPattern::compile("{*.rs,docs/*.md}").unwrap();
        assert!(mixed.is_match("build.rs"));
        assert!(!mixed.is_match("crates/core/lib.rs"));
        assert!(mixed.is_match("docs/README.md"));
        assert!(!mixed.is_match("README.md"));

        let range = GlobPattern::compile("file{1..3}.txt").unwrap();
        assert!(range.is_match("file1.txt"));
        assert!(range.is_match("file3.txt"));
        assert!(!range.is_match("file4.txt"));
    }

    #[test]
    fn negation_and_extglobs() {
        let bang = GlobPattern::compile("!*.md").unwrap();
        assert!(bang.is_match("src/app.ts"));
        assert!(!bang.is_match("docs/README.md"));

        let ext_not = GlobPattern::compile("!(*.ts|*.tsx)").unwrap();
        assert!(ext_not.is_match("src/app.js"));
        assert!(ext_not.is_match("README.md"));
        assert!(!ext_not.is_match("src/app.ts"));
        assert!(!ext_not.is_match("src/app.tsx"));

        let ext_not_braces = GlobPattern::compile("!(*.{ts,tsx})").unwrap();
        assert!(ext_not_braces.is_match("src/app.js"));
        assert!(!ext_not_braces.is_match("src/app.ts"));
        assert!(!ext_not_braces.is_match("src/app.tsx"));

        let prefix_not = GlobPattern::compile("!(*.test|*.spec).ts").unwrap();
        assert!(prefix_not.is_match("src/utils.ts"));
        assert!(!prefix_not.is_match("src/utils.test.ts"));
        assert!(!prefix_not.is_match("src/utils.spec.ts"));

        let dir_not = GlobPattern::compile("src/!(generated)/*.ts").unwrap();
        assert!(dir_not.is_match("src/app/index.ts"));
        assert!(!dir_not.is_match("src/generated/index.ts"));

        let plus = GlobPattern::compile("+(a|b).txt").unwrap();
        assert!(plus.is_match("a.txt"));
        assert!(plus.is_match("abba.txt"));
        assert!(!plus.is_match(".txt"));
        assert!(!plus.is_match("c.txt"));

        let at = GlobPattern::compile("@(foo|bar).ts").unwrap();
        assert!(at.is_match("foo.ts"));
        assert!(at.is_match("bar.ts"));
        assert!(!at.is_match("foobar.ts"));

        let q = GlobPattern::compile("?(pre-)file.ts").unwrap();
        assert!(q.is_match("file.ts"));
        assert!(q.is_match("pre-file.ts"));
        assert!(!q.is_match("pre-pre-file.ts"));
    }

    #[test]
    fn char_classes_and_dotfiles() {
        let cls = GlobPattern::compile("file[!0-9].ts").unwrap();
        assert!(cls.is_match("fileA.ts"));
        assert!(!cls.is_match("file5.ts"));

        let posix_digit = GlobPattern::compile("log-[[:digit:]][[:digit:]].txt").unwrap();
        assert!(posix_digit.is_match("log-09.txt"));
        assert!(!posix_digit.is_match("log-ab.txt"));

        let posix_alpha = GlobPattern::compile("[[:upper:]][[:lower:]]*.ts").unwrap();
        assert!(posix_alpha.is_match("App.ts"));
        assert!(!posix_alpha.is_match("app.ts"));

        let posix_neg = GlobPattern::compile("file[![:xdigit:]].txt").unwrap();
        assert!(posix_neg.is_match("filez.txt"));
        assert!(!posix_neg.is_match("filea.txt"));
        assert!(!posix_neg.is_match("fileF.txt"));

        // P3 #2: POSIX `[:...:]` inside bracket classes must not terminate bracket mode early
        // during brace scanning, and `[a-[:digit:]]` must not consume `[` as a range endpoint.
        let posix_brace_lit = GlobPattern::compile("[[:alpha:]{]").unwrap();
        assert!(posix_brace_lit.is_match("a"));
        assert!(posix_brace_lit.is_match("{"));
        assert!(!posix_brace_lit.is_match("1"));

        let posix_brace_set = GlobPattern::compile("[[:alpha:]{1,2}]").unwrap();
        assert!(posix_brace_set.is_match("a"));
        assert!(posix_brace_set.is_match("{"));
        assert!(posix_brace_set.is_match(","));
        assert!(posix_brace_set.is_match("}"));
        assert!(posix_brace_set.is_match("1"));
        assert!(posix_brace_set.is_match("2"));
        assert!(!posix_brace_set.is_match("3"));

        let posix_in_brace_alt = GlobPattern::compile("{[[:alpha:]{],9}").unwrap();
        assert!(posix_in_brace_alt.is_match("{"));
        assert!(posix_in_brace_alt.is_match("z"));
        assert!(posix_in_brace_alt.is_match("9"));
        assert!(!posix_in_brace_alt.is_match("8"));

        let range_before_posix = GlobPattern::compile("[a-[:digit:]]").unwrap();
        assert!(range_before_posix.is_match("a"));
        assert!(range_before_posix.is_match("-"));
        assert!(range_before_posix.is_match("7"));
        assert!(!range_before_posix.is_match("["));

        // P3 #3: POSIX `[:space:]` matches all 6 ASCII whitespace characters including `\x0b`.
        let posix_space = GlobPattern::compile("[[:space:]]").unwrap();
        for ws in [" ", "\t", "\n", "\x0b", "\x0c", "\r"] {
            assert!(
                posix_space.is_match(ws),
                "expected [[:space:]] to match {ws:?}"
            );
        }
        assert!(!posix_space.is_match("a"));

        let star = GlobPattern::compile("*").unwrap();
        assert!(star.is_match(".gitignore"));
        assert!(star.is_match("src/.env.local"));
    }

    #[test]
    fn globstar_boundaries_literal_parens_and_mixed_case_ranges() {
        // Non-segment `**` must not cross `/` or swallow `/`.
        let embedded = GlobPattern::compile("src/a**b.ts").unwrap();
        assert!(embedded.is_match("src/axxb.ts"));
        assert!(!embedded.is_match("src/a/nested/b.ts"));

        let slash_after_embedded = GlobPattern::compile("a**/b").unwrap();
        assert!(slash_after_embedded.is_match("ax/b"));
        assert!(!slash_after_embedded.is_match("ab"));

        // Literal parens inside extglobs (e.g. Next.js route groups).
        let route_group = GlobPattern::compile("!(src/app/(auth)/login.tsx)").unwrap();
        assert!(route_group.is_match("src/app/(auth)/signup.tsx"));
        assert!(!route_group.is_match("src/app/(auth)/login.tsx"));

        let alt_paren = GlobPattern::compile("!(foo(bar)|baz).ts").unwrap();
        assert!(alt_paren.is_match("qux.ts"));
        assert!(!alt_paren.is_match("foo(bar).ts"));
        assert!(!alt_paren.is_match("baz.ts"));

        // Mixed-case `{A..z}` is not expanded through `[` `\` `]`.
        let mixed = GlobPattern::compile("file{A..z}.ts").unwrap();
        assert!(mixed.is_match("file{A..z}.ts"));
    }

    /// Checked against picomatch 4.0.7.
    #[test]
    fn a_globstar_at_the_end_matches_the_path_before_it() {
        for (pattern, path, matches) in [
            ("src/**", "src", true),
            ("src/**", "src/a/b.ts", true),
            ("src/**", "srcs", false),
            ("src/**/**", "src", true),
            ("{src,vite.config.ts}/**", "vite.config.ts", true),
            ("{src/*,tests}/**", "src/a.ts", true),
            ("src/a?/**", "src/ab", true),
            ("src/@(ab|cd)/**", "src/ab", true),
            ("**/a.ts/**", "x/a.ts", true),
            (r"src/\*/**", "src/*", true),
            ("s*/**", "src", false),
            ("src/*/**", "src/a.ts", false),
            ("src/*/**", "src/lib/a.ts", true),
            ("src/**/*", "src", false),
        ] {
            let glob = GlobPattern::compile(pattern).unwrap();
            assert_eq!(glob.is_match(path), matches, "{pattern}: {path}");
        }
    }

    /// Checked against picomatch 4.0.7.
    #[test]
    fn wildcards_do_not_match_parent_directories() {
        for (pattern, path, matches) in [
            ("../*.ts", "../a.ts", true),
            ("../*.ts", "../../a.ts", false),
            ("../**/*.ts", "../a.ts", true),
            ("../**/*.ts", "../b/a.ts", true),
            ("../**/*.ts", "../../b/a.ts", false),
            ("../**", "../../a.ts", false),
            ("../*/a.ts", "../../a.ts", false),
            ("../../{a,b}/*.ts", "../../b/a.ts", true),
            ("**/*.ts", "../a.ts", false),
        ] {
            let glob = GlobPattern::compile(pattern).unwrap();
            assert_eq!(glob.is_match(path), matches, "{pattern}: {path}");
        }
    }

    /// Leaving some out would silently skip files.
    #[test]
    fn too_many_alternatives_are_an_error() {
        assert!(GlobPattern::compile("{1..64}{1..64}.ts").is_ok());
        let pattern = "{1..100}{1..100}.ts";
        assert_eq!(
            GlobPattern::compile(pattern).unwrap_err(),
            GlobError::TooManyAlternatives(pattern.to_owned())
        );
    }

    #[test]
    fn fast_and_simple_matchers_equal_dp_on_tricky_globs() {
        let patterns = [
            "package.json",
            "src/index.ts",
            "*.ts",
            "a*b*c.ts",
            "src/*.ts",
            "**/*.ts",
            "src/**/*.ts",
            "src/**/*",
            "**/package.json",
            "src/**/foo/bar.ts",
            "src/**",
            "**/a/**",
            "{src/*,tests}/**",
            "**/a*b/c",
            "**/a*b/c*d/e",
            "**/*/x",
            "**/a/b",
            "**/a*b",
            "**/*a/b",
            "log-[[:digit:]]?.txt",
            "**/[a-z]*/[0-9]*.rs",
            "**/é*ö/*.ts",
        ];
        let paths = [
            "",
            "package.json",
            "a/package.json",
            "xpackage.json",
            "src",
            "src/",
            "src/index.ts",
            "src/.ts",
            "src/a.ts",
            "src/a/b.ts",
            "src/foo/bar.ts",
            "src/x/y/foo/bar.ts",
            "src/xfoo/bar.ts",
            "tests",
            "tests/a.rs",
            "a1b/x/a2b/c",
            "a1b/c1d/x/a2b/c2d/e",
            "a/b/x",
            "a/a/b",
            "a1/a2b",
            "xa1a/b",
            "axb1c2c.ts",
            "x/ab/a/c",
            "x/ab/a",
            "log-0a.txt",
            "log-0/.txt",
            "dir/ab/99.rs",
            "dir/éxö/file.ts",
            "README.md",
            "a/b",
            "src/c",
        ];
        for pattern in
            patterns
                .iter()
                .chain([&"{**,src}/**", &"{a/**,b}/**", &"{**,a}/c", &"a/{**,b}/**"])
        {
            let compiled = GlobPattern::compile(pattern).unwrap();
            let rest = pattern.trim_start_matches('!');
            let ends_in_braces = strip_globstar_end(rest).is_some_and(|start| start.ends_with('}'));
            let branch_tokens: Vec<Vec<Token>> = expand_top_level_braces(rest)
                .unwrap()
                .into_iter()
                .map(|raw| parse_branch_tokens(&raw, ends_in_braces).unwrap().1)
                .collect();
            for path in paths {
                let normalized = path.strip_prefix("./").unwrap_or(path);
                let basename = normalized.rsplit('/').next().unwrap_or(normalized);
                let (parents, below) = split_parents(normalized);
                for (branch, tokens) in compiled.branches.iter().zip(&branch_tokens) {
                    let text = if branch.match_base {
                        basename
                    } else if branch.parents == parents {
                        below
                    } else {
                        continue;
                    };
                    let expected = match_tokens(tokens, text);
                    assert_eq!(
                        branch.fast.is_match(text),
                        expected,
                        "FastMatcher mismatch for pattern={pattern:?} path={path:?}"
                    );
                    if !matches!(branch.fast, FastMatcher::Complex(_)) {
                        assert_eq!(
                            match_simple(tokens, text),
                            expected,
                            "match_simple mismatch for pattern={pattern:?} path={path:?}"
                        );
                    }
                }
            }
        }

        let compiled = GlobPattern::compile("{**,src}/**").unwrap();
        for path in ["README.md", "a/b", "src", "src/c"] {
            assert!(
                compiled.is_match(path),
                "expected {{**,src}}/** to match {path}"
            );
        }
    }

    #[test]
    fn nested_extglob_redos_runs_in_polynomial_time() {
        let pattern = "*(*(*(*(*(a)))))b";
        let compiled = GlobPattern::compile(pattern).unwrap();
        let started = std::time::Instant::now();
        assert!(!compiled.is_match(&"a".repeat(28)));
        assert!(compiled.is_match(&format!("{}b", "a".repeat(28))));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "nested extglob took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn deeply_nested_patterns_return_too_deeply_nested_error() {
        let deep_extglob = format!("{}a{}", "*(".repeat(40), ")".repeat(40));
        assert_eq!(
            GlobPattern::compile(&deep_extglob).unwrap_err(),
            GlobError::TooDeeplyNested(deep_extglob)
        );

        let deep_braces = format!("{}b{}", "{a,".repeat(40), "}".repeat(40));
        assert_eq!(
            GlobPattern::compile(&deep_braces).unwrap_err(),
            GlobError::TooDeeplyNested(deep_braces)
        );
    }

    #[test]
    fn long_flat_extglob_sequence_does_not_overflow_stack() {
        let pattern = "?(a)".repeat(5_000);
        let compiled = GlobPattern::compile(&pattern).unwrap();
        let handle = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || {
                assert!(compiled.is_match(&"a".repeat(10)));
                assert!(!compiled.is_match("x"));
            })
            .unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn mismatched_prefix_does_not_expand_trailing_extglob_alternatives() {
        let pattern = "src/@(a/b|c)/**";
        let path = format!("{}x", "d/".repeat(2_000));
        let (_, tokens) = parse_branch_tokens(pattern, false).unwrap();
        let chars: Vec<char> = path.chars().collect();
        let mut slice_memo = SliceMemo::new();
        let mut visited_count = 0usize;
        let started = std::time::Instant::now();
        let matched =
            match_tokens_iterative(&tokens, &chars, 0, &mut slice_memo, &mut visited_count);
        assert!(!matched);
        assert!(
            visited_count <= 2,
            "mismatched prefix expanded too many states: {visited_count}"
        );
        assert!(
            slice_memo.is_empty(),
            "mismatched prefix should not evaluate trailing alternatives: {} memo entries",
            slice_memo.len()
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "mismatched prefix took too long: {:?}",
            started.elapsed()
        );
    }
}
