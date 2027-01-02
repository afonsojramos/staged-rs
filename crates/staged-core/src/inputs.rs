//! The files that decide the result of a check, as the user declares them.
//!
//! A pattern that is misunderstood leads to a wrong skip. Three rules prevent that:
//!
//! - The meaning of a pattern depends only on its text, never on what is on disk. A run looks at
//!   the disk before and after it hides unstaged edits, and a file can be missing in between.
//! - When an entry has two meanings, such as `app/[id].ts`, both count. An exception only has the
//!   stricter one.
//! - A pattern that cannot be split into directories is an error in the config.

use std::borrow::Cow;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::glob::{GlobError, GlobPattern};
use crate::resolver::ResolveError;

/// The files that decide the result of a task that only reads. The task is skipped until one of
/// them changes; see [`CacheMode::Inputs`](crate::CacheMode::Inputs).
#[derive(Debug, Clone)]
pub struct Inputs {
    /// Clean absolute repository root matching [`Self::dir`]'s path form.
    pub(crate) repo_root: PathBuf,
    /// Clean absolute directory that the patterns are relative to (may be outside `repo_root`,
    /// for example when a submodule uses a parent repository's config).
    pub(crate) dir: PathBuf,
    /// Reason why `repo_root` or `dir` could not be resolved unambiguously (for example a broken
    /// symlink before `..`), causing `cache::inputs` to decline caching.
    pub(crate) ambiguous_dir: Option<String>,
    pub(crate) include: Vec<InputPattern>,
    pub(crate) exclude: Vec<InputPattern>,
}

#[derive(Debug, Clone)]
pub(crate) struct InputPattern {
    /// As the user wrote it.
    pub text: String,
    pub kind: Kind,
}

#[derive(Debug, Clone)]
pub(crate) enum Kind {
    /// One file outside the repository, as an absolute path.
    Outside(PathBuf),
    Inside(InputGlob),
}

/// Files in the repository.
#[derive(Debug, Clone)]
pub(crate) struct InputGlob {
    /// The directories at the start of the pattern, relative to the repository root. The empty
    /// name is the root.
    pub base: String,
    /// What matches below `base`. `None` stands for everything.
    rest: Option<Rest>,
    /// Whether names that differ only in case are the same.
    ignore_case: bool,
}

#[derive(Debug, Clone)]
struct Rest {
    matcher: Matcher,
    /// The same pattern, split at its slashes.
    segments: Vec<Segment>,
    /// The pattern has no slash, so it matches a name in every directory, like in `files`.
    any_directory: bool,
}

#[derive(Debug, Clone)]
enum Segment {
    /// `**`: any number of names.
    Names,
    /// `*`: any one name.
    Name,
    One(Matcher),
    /// Something else that can match a slash, such as `a**`.
    Unclear,
}

impl Segment {
    fn new(part: &str, reading: Reading) -> Result<Self, GlobError> {
        Ok(match part {
            "**" => Self::Names,
            "*" => Self::Name,
            _ if part.contains("**") => Self::Unclear,
            _ => Self::One(Matcher::new("./", part, reading)?),
        })
    }
}

/// How to read a pattern.
#[derive(Debug, Clone, Copy)]
struct Reading {
    /// Names with brackets, such as `[id].ts`, also stand for themselves.
    literal_brackets: bool,
    /// Git compares names exactly, but on most Windows and macOS disks `Src` and `src` are one
    /// directory.
    ignore_case: bool,
}

/// Where the disk usually ignores case.
const IGNORES_CASE: bool = cfg!(any(windows, target_os = "macos"));

impl Inputs {
    /// `patterns` are relative to `dir`, and mean the same as in
    /// [`FilePatterns::list`](crate::FilePatterns::list), with one addition: a pattern that
    /// matches a directory stands for everything in it.
    ///
    /// ```
    /// use std::path::Path;
    /// use staged_core::Inputs;
    ///
    /// let inputs = Inputs::new(
    ///     Path::new("/repo"),
    ///     Path::new("/repo"),
    ///     vec!["src".into(), "tsconfig.json".into(), "!src/generated".into()],
    /// )?;
    /// assert!(inputs.covers("src/app.ts"));
    /// assert!(inputs.covers("tsconfig.json"));
    /// assert!(!inputs.covers("src/generated/types.ts"));
    /// # Ok::<(), staged_core::ResolveError>(())
    /// ```
    pub fn new(repo_root: &Path, dir: &Path, patterns: Vec<String>) -> Result<Self, ResolveError> {
        Self::parse(repo_root, dir, patterns, IGNORES_CASE)
    }

    /// Directory that the input patterns are relative to.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Inclusion patterns as originally supplied, in declaration order.
    pub fn include_patterns(&self) -> impl Iterator<Item = &str> {
        self.include.iter().map(|pattern| pattern.text.as_str())
    }

    /// Exclusion patterns as originally supplied (including their leading `!`), in declaration
    /// order.
    pub fn exclude_patterns(&self) -> impl Iterator<Item = &str> {
        self.exclude.iter().map(|pattern| pattern.text.as_str())
    }

    fn parse(
        repo_root: &Path,
        dir: &Path,
        patterns: Vec<String>,
        ignore_case: bool,
    ) -> Result<Self, ResolveError> {
        let (norm_root, norm_dir, ambiguous_dir) = normalize_pair(repo_root, dir);
        let mut inputs = Self {
            repo_root: norm_root,
            dir: norm_dir,
            ambiguous_dir,
            include: Vec::new(),
            exclude: Vec::new(),
        };
        for text in patterns {
            // `!(a|b)` is an extended glob.
            let exception = text
                .strip_prefix('!')
                .filter(|pattern| !pattern.starts_with('('))
                .map(str::to_owned);
            let is_exception = exception.is_some();
            // More than the user meant is safe for an entry, and not for an exception.
            let reading = Reading {
                literal_brackets: !is_exception,
                ignore_case: ignore_case && !is_exception,
            };
            let pattern = exception.as_deref().unwrap_or(&text);
            let kind = Kind::parse(&inputs.repo_root, &inputs.dir, pattern, reading)
                .map_err(|reason| invalid(&text, &reason))?;
            let list = if is_exception {
                &mut inputs.exclude
            } else {
                &mut inputs.include
            };
            list.push(InputPattern { text, kind });
        }
        if let ([], [exception, ..]) = (&inputs.include[..], &inputs.exclude[..]) {
            let reason = "it is an exception, and no other entry selects files";
            return Err(invalid(&exception.text, reason));
        }
        Ok(inputs)
    }

    /// Whether a change to this file, relative to the repository root, can change the result.
    pub fn covers(&self, path: &str) -> bool {
        self.include.iter().any(|pattern| pattern.kind.covers(path)) && !self.excludes(path)
    }

    pub(crate) fn excludes(&self, path: &str) -> bool {
        self.exclude.iter().any(|pattern| pattern.kind.covers(path))
    }

    /// Whether the exceptions leave no file in this directory.
    pub(crate) fn excludes_directory(&self, dir: &str) -> bool {
        let mut exceptions = self.exclude.iter();
        exceptions.any(|pattern| pattern.kind.covers_all_in(dir))
    }
}

fn invalid(pattern: &str, reason: &str) -> ResolveError {
    ResolveError::InvalidInput {
        pattern: pattern.to_owned(),
        reason: reason.to_owned(),
    }
}

impl Kind {
    fn parse(
        repo_root: &Path,
        dir: &Path,
        pattern: &str,
        reading: Reading,
    ) -> Result<Self, String> {
        if pattern.trim().is_empty() {
            return Err("it is empty".into());
        }
        if pattern.starts_with('/') || Path::new(pattern).is_absolute() {
            return Err("write a path relative to the config, without a slash at the start".into());
        }
        if pattern.starts_with('!') && !pattern.starts_with("!(") {
            return Err("write one `!` for an exception".into());
        }
        if has_slash_in_group(pattern) {
            return Err("write one entry for each alternative that has a slash".into());
        }
        if reading.literal_brackets && bracket_readings(pattern).is_none() {
            return Err(format!(
                "it has more than {MAX_BRACKET_GROUPS} pairs of brackets"
            ));
        }
        let parts: Vec<&str> = pattern
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect();
        let up = parts.iter().take_while(|part| **part == "..").count();
        let mut path = dir.to_path_buf();
        for _ in 0..up {
            path.pop();
        }
        let mut rest = &parts[up..];
        if rest.contains(&"..") {
            return Err("`..` only works at the start".into());
        }
        // The start that names directories. The last part can also be a file.
        while let [name, tail @ ..] = rest
            && !tail.is_empty()
            && !name.contains(SPECIAL_CHARACTERS)
        {
            path.push(name);
            rest = tail;
        }
        let Some(base) = repo_path(&path, repo_root) else {
            return match rest {
                [name] if !name.contains(SPECIAL_CHARACTERS) => {
                    let joined = path.join(name);
                    if let Some(base) = repo_path(&joined, repo_root) {
                        Ok(Self::Inside(InputGlob {
                            base,
                            rest: None,
                            ignore_case: reading.ignore_case,
                        }))
                    } else {
                        Ok(Self::Outside(joined))
                    }
                }
                _ => Err("it selects more than one file outside the repository".into()),
            };
        };
        let ignore_case = reading.ignore_case;
        if rest.is_empty() {
            return Ok(Self::Inside(InputGlob {
                base,
                rest: None,
                ignore_case,
            }));
        }
        let any_directory = !pattern.contains('/');
        // A glob without a slash would match in every directory.
        let anchor = if any_directory { "" } else { "./" };
        let segments: Result<Vec<_>, GlobError> = rest
            .iter()
            .map(|part| Segment::new(part, reading))
            .collect();
        Ok(Self::Inside(InputGlob {
            base,
            rest: Some(Rest {
                matcher: Matcher::new(anchor, &rest.join("/"), reading)
                    .map_err(|error| error.to_string())?,
                segments: segments.map_err(|error| error.to_string())?,
                any_directory,
            }),
            ignore_case,
        }))
    }

    fn inside(&self) -> Option<&InputGlob> {
        match self {
            Self::Outside(_) => None,
            Self::Inside(pattern) => Some(pattern),
        }
    }

    /// Whether the pattern selects this file, relative to the repository root.
    pub(crate) fn covers(&self, path: &str) -> bool {
        self.inside().is_some_and(|pattern| pattern.covers(path))
    }

    /// Whether the pattern selects every file in this directory, whatever its name is.
    fn covers_all_in(&self, dir: &str) -> bool {
        self.inside()
            .is_some_and(|pattern| pattern.covers_all_in(dir))
    }

    /// Whether the pattern can select a file in this directory, which Git lists without looking into
    /// it: one that is ignored, that is another repository, or that is a link. An entry without a
    /// slash only does when it matches the name of the directory. It would search every build
    /// directory, and one submodule anywhere would stop `tsconfig.json` from working.
    pub(crate) fn reaches_into(&self, dir: &str) -> bool {
        self.inside()
            .is_some_and(|pattern| pattern.reaches_into(dir))
    }

    /// The same for a directory that Git ignores. Installed packages only count when the pattern
    /// names them: there are too many, and an installation is noticed anyway.
    pub(crate) fn searches_ignored(&self, dir: &str) -> bool {
        self.inside().is_some_and(|pattern| {
            let is_package = dir.split('/').any(|name| name == PACKAGES);
            pattern.reaches_into(dir) && (!is_package || pattern.names_packages())
        })
    }

    /// Whether the pattern matches a name in every directory, and this directory is among them.
    pub(crate) fn is_name_searched_in(&self, dir: &str) -> bool {
        self.inside().is_some_and(|pattern| {
            let any_directory = pattern.rest.as_ref().is_some_and(|rest| rest.any_directory);
            any_directory && pattern.below_base(dir).is_some()
        })
    }
}

const PACKAGES: &str = "node_modules";

impl InputGlob {
    fn covers(&self, path: &str) -> bool {
        let Some(path) = self.below_base(path) else {
            return false;
        };
        let Some(rest) = &self.rest else {
            return true;
        };
        // The file, or a directory that contains it.
        let mut name = Some(path);
        while let Some(path) = name {
            let parent = path.rsplit_once('/');
            let candidate = match parent {
                Some((_, last)) if rest.any_directory => last,
                _ => path,
            };
            if rest.matcher.matches(candidate) {
                return true;
            }
            name = parent.map(|(dir, _)| dir);
        }
        false
    }

    fn reaches_into(&self, dir: &str) -> bool {
        if self.is_base(dir) || below(&self.base, dir, self.ignore_case).is_some() {
            return true;
        }
        let Some(below_base) = self.below_base(dir) else {
            return false;
        };
        let Some(rest) = &self.rest else {
            return true;
        };
        if rest.any_directory {
            return self.covers(dir);
        }
        let mut segments = rest.segments.iter();
        for name in below_base.split('/') {
            match segments.next() {
                Some(Segment::Name) => {}
                Some(Segment::One(segment)) if segment.matches(name) => {}
                Some(Segment::One(_)) => return false,
                // Or the pattern matched a directory above this one.
                Some(Segment::Names | Segment::Unclear) | None => return true,
            }
        }
        true
    }

    fn covers_all_in(&self, dir: &str) -> bool {
        if self.covers(dir) {
            return true;
        }
        let names: Vec<&str> = match self.below_base(dir) {
            Some(below) => below.split('/').collect(),
            None if self.is_base(dir) => Vec::new(),
            None => return false,
        };
        match &self.rest {
            None => true,
            Some(rest) if rest.any_directory => {
                matches!(rest.segments[..], [Segment::Name | Segment::Names])
            }
            Some(rest) => matches_every_name_in(&rest.segments, &names),
        }
    }

    fn names_packages(&self) -> bool {
        // `*` matches the name too, but does not mean it.
        let means_packages = |segment: &Matcher| segment.matches(PACKAGES) && !segment.matches("a");
        let mut segments = self.rest.iter().flat_map(|rest| &rest.segments);
        self.base.split('/').any(|name| name == PACKAGES)
            || segments
                .any(|segment| matches!(segment, Segment::One(matcher) if means_packages(matcher)))
    }

    fn is_base(&self, dir: &str) -> bool {
        same_name(dir, &self.base, self.ignore_case)
    }

    fn below_base<'a>(&self, path: &'a str) -> Option<&'a str> {
        below(path, &self.base, self.ignore_case)
    }
}

/// Whether the pattern matches whatever is directly in the directory with these names. What it
/// matches there can be a directory, which stands for everything in it.
fn matches_every_name_in(segments: &[Segment], names: &[&str]) -> bool {
    let Some((first, rest)) = segments.split_first() else {
        // The pattern ends above this directory.
        return !names.is_empty();
    };
    match (first, names.split_first()) {
        // One more name, whatever it is. `*/**` needs two.
        (Segment::Names, None) => rest.is_empty() || matches_every_name_in(rest, names),
        (Segment::Name, None) => rest.is_empty(),
        (Segment::One(_), None) | (Segment::Unclear, _) => false,
        (Segment::Names, Some((_, below))) => {
            matches_every_name_in(rest, names) || matches_every_name_in(segments, below)
        }
        (Segment::Name, Some((_, below))) => matches_every_name_in(rest, below),
        (Segment::One(segment), Some((name, below))) => {
            segment.matches(name) && matches_every_name_in(rest, below)
        }
    }
}

/// Matches a name, or a path below the base of a pattern.
#[derive(Debug, Clone)]
enum Matcher {
    Name {
        name: String,
        ignore_case: bool,
    },
    Glob {
        exact: Vec<GlobPattern>,
        /// In lower case, for names in lower case.
        lower: Vec<GlobPattern>,
    },
}

impl Matcher {
    fn new(anchor: &str, text: &str, reading: Reading) -> Result<Self, GlobError> {
        if !text.contains(SPECIAL_CHARACTERS) {
            return Ok(Self::Name {
                name: text.to_owned(),
                ignore_case: reading.ignore_case,
            });
        }
        let readings = reading
            .literal_brackets
            .then(|| bracket_readings(text))
            .flatten();
        let texts: Vec<String> = readings
            .unwrap_or_else(|| vec![text.to_owned()])
            .into_iter()
            .map(|text| format!("{anchor}{text}"))
            .collect();
        let compile = |texts: &[String]| -> Result<Vec<GlobPattern>, GlobError> {
            texts
                .iter()
                .map(|text| GlobPattern::compile(text))
                .collect()
        };
        let exact = compile(&texts)?;
        let lower = if reading.ignore_case {
            compile(
                &texts
                    .iter()
                    .map(|text| text.to_lowercase())
                    .collect::<Vec<_>>(),
            )?
        } else {
            Vec::new()
        };
        Ok(Self::Glob { exact, lower })
    }

    fn matches(&self, path: &str) -> bool {
        match self {
            Self::Name { name, ignore_case } => same_name(path, name, *ignore_case),
            Self::Glob { exact, lower } => {
                exact.iter().any(|glob| glob.is_match(path))
                    || (!lower.is_empty() && {
                        let path = path.to_lowercase();
                        lower.iter().any(|glob| glob.is_match(&path))
                    })
            }
        }
    }
}

/// Whether braces, parentheses, or brackets contain a slash, so that the pattern cannot be split
/// into directories.
fn has_slash_in_group(pattern: &str) -> bool {
    let mut depth = 0_usize;
    pattern.chars().any(|c| {
        match c {
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        c == '/' && depth > 0
    })
}

/// `!`, `+`, and `@` only mean something in front of a parenthesis.
const SPECIAL_CHARACTERS: [char; 9] = ['*', '?', '[', ']', '{', '}', '(', ')', '\\'];
/// Common in the names of routes, such as `[slug]` and `(shop)`.
const BRACKETS: [char; 4] = ['[', ']', '(', ')'];

/// Most groups of brackets in one pattern. Each one doubles the readings.
const MAX_BRACKET_GROUPS: usize = 6;

/// Every way to read the brackets in `text`: each group is a part of a name or of a glob, on its
/// own. In `[a-z]*/[slug].[jt]s`, only the second one is a name. `None` when there are too many.
fn bracket_readings(text: &str) -> Option<Vec<String>> {
    let mut readings = vec![String::new()];
    let mut groups = 0;
    let mut rest = text;
    while let Some((start, end)) = next_group(rest) {
        groups += 1;
        if groups > MAX_BRACKET_GROUPS {
            return None;
        }
        let (before, group) = (&rest[..start], &rest[start..end]);
        let name = escape_brackets(group);
        readings = readings
            .iter()
            .flat_map(|reading| [group, &name].map(|group| format!("{reading}{before}{group}")))
            .collect();
        rest = &rest[end..];
    }
    for reading in &mut readings {
        reading.push_str(rest);
        // The parenthesis of `!(a)` is a part of the name now, and a `!` alone negates the pattern.
        if reading.starts_with(r"!\(") {
            reading.insert(0, '\\');
        }
    }
    Some(readings)
}

/// Start and end of the first group of brackets, with the groups inside it.
fn next_group(text: &str) -> Option<(usize, usize)> {
    let mut start = 0;
    let mut depth = 0_usize;
    let mut escaped = false;
    for (index, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '[' | '(' => {
                if depth == 0 {
                    start = index;
                }
                depth += 1;
            }
            ']' | ')' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    return Some((start, index + 1));
                }
            }
            _ => {}
        }
    }
    None
}

fn escape_brackets(text: &str) -> String {
    let mut escaped = String::new();
    for c in text.chars() {
        if BRACKETS.contains(&c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Normalize `(repo_root, dir)` into matching clean paths with no embedded `..` components,
/// resolving existing symlinks left-to-right BEFORE collapsing `..` so `/work/link/../missing/..`
/// resolves `link/..` against the symlink target rather than stripping `link` lexically.
/// Returns an ambiguity reason when an unresolvable symlink or inaccessible component prevents
/// safe normalization.
fn normalize_pair(repo_root: &Path, dir: &Path) -> (PathBuf, PathBuf, Option<String>) {
    if let (Ok(canon_root), Ok(canon_dir)) =
        (std::fs::canonicalize(repo_root), std::fs::canonicalize(dir))
    {
        return (
            strip_windows_verbatim_prefix(&canon_root),
            strip_windows_verbatim_prefix(&canon_dir),
            None,
        );
    }
    let mut ambiguous = None;
    let resolve = |path: &Path, label: &str, ambiguous: &mut Option<String>| {
        if let Some(resolved) = resolve_path_preserving_symlinks(path) {
            resolved
        } else {
            ambiguous.get_or_insert_with(|| {
                format!(
                    "{label} `{}` cannot be resolved unambiguously",
                    path.display()
                )
            });
            let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
            normalize_lexical(&strip_windows_verbatim_prefix(&abs))
        }
    };
    let norm_root = resolve(repo_root, "repository root", &mut ambiguous);
    let norm_dir = resolve(dir, "config directory", &mut ambiguous);
    (norm_root, norm_dir, ambiguous)
}

/// Resolve `path` component-by-component left-to-right, canonicalizing existing symlinks BEFORE
/// applying `Component::ParentDir` (`..`). Returns `None` if an existing symlink cannot be
/// canonicalized (broken/cyclic) or an ancestor cannot be inspected, making `..` ambiguous.
fn resolve_path_preserving_symlinks(path: &Path) -> Option<PathBuf> {
    let abs = std::path::absolute(path).ok()?;
    let abs = strip_windows_verbatim_prefix(&abs);
    if let Ok(canon) = std::fs::canonicalize(&abs) {
        return Some(strip_windows_verbatim_prefix(&canon));
    }

    let mut resolved = PathBuf::new();
    let mut missing_depth = 0usize;
    for comp in abs.components() {
        match comp {
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => resolved.push(Component::RootDir),
            Component::CurDir => {}
            Component::Normal(name) => {
                if missing_depth > 0 {
                    resolved.push(name);
                    missing_depth += 1;
                    continue;
                }
                let next = resolved.join(name);
                match std::fs::symlink_metadata(&next) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        let canon = std::fs::canonicalize(&next).ok()?;
                        resolved = strip_windows_verbatim_prefix(&canon);
                    }
                    Ok(_) => {
                        resolved = next;
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {
                        // Canonicalize the existing prefix once before appending missing
                        // components so OS casing and ancestor symlinks match `repo_root`.
                        if !resolved.as_os_str().is_empty()
                            && let Ok(canon) = std::fs::canonicalize(&resolved)
                        {
                            resolved = strip_windows_verbatim_prefix(&canon);
                        }
                        resolved.push(name);
                        missing_depth = 1;
                    }
                    Err(_) => return None,
                }
            }
            Component::ParentDir => {
                if missing_depth > 0 {
                    resolved.pop();
                    missing_depth -= 1;
                } else {
                    if !resolved.as_os_str().is_empty() {
                        let canon = std::fs::canonicalize(&resolved).ok()?;
                        resolved = strip_windows_verbatim_prefix(&canon);
                    }
                    if matches!(
                        resolved.components().next_back(),
                        Some(Component::Normal(_))
                    ) {
                        resolved.pop();
                    }
                }
            }
        }
    }

    if missing_depth == 0
        && let Ok(canon) = std::fs::canonicalize(&resolved)
    {
        return Some(strip_windows_verbatim_prefix(&canon));
    }
    Some(resolved)
}

fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(plain) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(plain);
        }
    }
    path.to_path_buf()
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                None | Some(Component::ParentDir | Component::CurDir) => {
                    out.push(comp);
                }
            },
            other => out.push(other),
        }
    }
    out
}

/// `path` relative to the repository root, or `None` when it is outside.
pub(crate) fn repo_path(path: &Path, repo_root: &Path) -> Option<String> {
    let rest = path.strip_prefix(repo_root).ok()?;
    let mut names: Vec<Cow<'_, str>> = Vec::new();
    for part in rest.components() {
        match part {
            Component::Normal(s) => names.push(s.to_string_lossy()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(names.join("/"))
}

fn same_name(a: &str, b: &str, ignore_case: bool) -> bool {
    a == b || (ignore_case && a.to_lowercase() == b.to_lowercase())
}

/// `path` relative to `dir`, or `None` when it is not inside. The empty name is the root.
pub(crate) fn below<'a>(path: &'a str, dir: &str, ignore_case: bool) -> Option<&'a str> {
    if dir.is_empty() {
        return (!path.is_empty()).then_some(path);
    }
    if let Some(rest) = path.strip_prefix(dir) {
        return rest.strip_prefix('/').filter(|rest| !rest.is_empty());
    }
    if !ignore_case {
        return None;
    }
    // Name by name, because a letter can have another length in lower case.
    dir.split('/').try_fold(path, |path, expected| {
        let (name, rest) = path.split_once('/')?;
        (same_name(name, expected, true) && !rest.is_empty()).then_some(rest)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs_with(dir: &str, patterns: &[&str], ignore_case: bool) -> Result<Inputs, String> {
        let root = Path::new("/no/such/repo");
        let patterns = patterns.iter().map(|pattern| (*pattern).to_owned());
        Inputs::parse(root, &root.join(dir), patterns.collect(), ignore_case)
            .map_err(|error| error.to_string())
    }

    fn inputs(dir: &str, patterns: &[&str]) -> Result<Inputs, String> {
        inputs_with(dir, patterns, false)
    }

    const APP: &str = "packages/app";

    #[test]
    fn patterns_cover_the_files_that_they_name() {
        for (dir, pattern, covered, not_covered) in [
            // Without a slash, in every directory below the config, and nowhere else.
            (
                APP,
                "tsconfig.json",
                &[
                    "packages/app/tsconfig.json",
                    "packages/app/src/tsconfig.json",
                ][..],
                &["packages/ui/tsconfig.json", "packages/app/x.json"][..],
            ),
            (
                APP,
                "*.ts",
                &["packages/app/src/deep/a.ts"],
                &["packages/ui/src/b.ts"],
            ),
            (
                APP,
                "*.{ts,css}",
                &["packages/app/src/deep/a.css"],
                &["packages/app/src/a.js"],
            ),
            // With a slash, from the config.
            (
                APP,
                "./*.ts",
                &["packages/app/a.ts"],
                &["packages/app/src/a.ts"],
            ),
            (
                APP,
                "./tsconfig.json",
                &["packages/app/tsconfig.json"],
                &["packages/app/src/tsconfig.json"],
            ),
            (
                APP,
                "src/*.ts",
                &["packages/app/src/a.ts"],
                &["packages/app/src/deep/a.ts"],
            ),
            (
                APP,
                "src/**/*.ts",
                &["packages/app/src/deep/a.ts", "packages/app/src/a.ts"],
                &["packages/ui/src/a.ts", "packages/app/lib/src/a.ts"],
            ),
            (
                APP,
                "src/a.ts",
                &["packages/app/src/a.ts"],
                &["packages/app/src/b.ts"],
            ),
            // Through `..`, also back into the config's own directory.
            (
                APP,
                "../../packages/**/*.ts",
                &["packages/app/src/a.ts"],
                &["root.ts"],
            ),
            (
                APP,
                "../*/src/**/*.ts",
                &["packages/app/src/a.ts"],
                &["packages/app/a.ts"],
            ),
            (
                APP,
                "../ui/**",
                &["packages/ui/src/b.ts"],
                &["packages/app/src/a.ts"],
            ),
            (APP, "..", &["packages/ui/src/b.ts"], &["root.json"]),
            (APP, "../..", &["root.json", "packages/ui/b.ts"], &[]),
            (
                APP,
                "../../root.json",
                &["root.json"],
                &["packages/app/root.json"],
            ),
            ("", "../repo/src/*.ts", &["src/a.ts"], &["a.ts"]),
            (APP, ".", &["packages/app/a.ts"], &["packages/ui/a.ts"]),
            // A directory stands for everything in it, also when a glob matches it.
            (
                APP,
                "src",
                &["packages/app/src/deep/x.css", "packages/app/lib/src/x.css"],
                &["packages/app/srcs/x.css", "packages/ui/src/x.css"],
            ),
            (
                APP,
                "src/",
                &["packages/app/src/x.css"],
                &["packages/app/x.css", "packages/app/lib/src/x.css"],
            ),
            (
                "",
                "packages/*/src",
                &["packages/ui/src/deep/b.css"],
                &["packages/ui/b.css"],
            ),
            (
                "",
                "packages/{app,ui}/src",
                &["packages/ui/src/deep/b.css"],
                &["packages/ui/b.css"],
            ),
            // Brackets have two meanings, and both count.
            (
                APP,
                "app/[slug]",
                &["packages/app/app/[slug]/x.ts", "packages/app/app/s/x.ts"],
                &["packages/app/app/x/x.ts"],
            ),
            (
                APP,
                "app/[slug]/*.{ts,tsx}",
                &["packages/app/app/[slug]/x.tsx"],
                &["packages/app/app/[slug]/x.css"],
            ),
            (
                APP,
                "app/(shop)/[[...all]]/page.ts",
                &["packages/app/app/(shop)/[[...all]]/page.ts"],
                &["packages/app/app/(shop)/page.ts"],
            ),
            (APP, "[id].ts", &["packages/app/app/[id].ts"], &[]),
            (
                APP,
                "!(*.test).ts",
                &["packages/app/app/a.ts", "packages/app/!(x.test).ts"],
                &["packages/app/app/a.test.ts", "packages/app/a.css"],
            ),
            (
                APP,
                r"\[a\]/[id].ts",
                &["packages/app/[a]/[id].ts", "packages/app/[a]/i.ts"],
                &["packages/app/a/i.ts"],
            ),
            // Each pair of brackets on its own.
            (
                APP,
                "[a-c]*/[id]/page.[jt]s",
                &[
                    "packages/app/app/[id]/page.ts",
                    "packages/app/app/i/page.js",
                ],
                &[
                    "packages/app/lib/[id]/page.ts",
                    "packages/app/app/[id]/page.cs",
                ],
            ),
            (
                APP,
                "app/[[...all]].[jt]s{,x}",
                &["packages/app/app/[[...all]].tsx"],
                &["packages/app/app/[[...all]].css"],
            ),
            (
                APP,
                r"app/\[id\].ts",
                &["packages/app/app/[id].ts"],
                &["packages/app/app/i.ts"],
            ),
            (
                "",
                "node_modules/@acme/x/*.json",
                &["node_modules/@acme/x/package.json"],
                &["node_modules/acme/x/package.json"],
            ),
        ] {
            let inputs = inputs(dir, &[pattern]).unwrap();
            for path in covered {
                assert!(inputs.covers(path), "{pattern}: {path}, {inputs:?}");
            }
            for path in not_covered {
                assert!(!inputs.covers(path), "{pattern}: {path}, {inputs:?}");
            }
        }
    }

    #[test]
    fn exceptions_apply_to_every_pattern() {
        let patterns = ["src", "*.json", "!*.test.ts", "!src/gen", "!app/[id].ts"];
        let inputs = inputs(APP, &patterns).unwrap();
        assert!(inputs.covers("packages/app/src/a.ts"));
        assert!(inputs.covers("packages/app/src/deep/x.json"));
        assert!(!inputs.covers("packages/app/src/deep/a.test.ts"));
        assert!(!inputs.covers("packages/app/src/gen/deep/a.ts"));
        // Only as a glob: otherwise an exception takes away more than it says.
        assert!(inputs.excludes("packages/app/app/i.ts"));
        assert!(!inputs.excludes("packages/app/app/[id].ts"));
    }

    #[test]
    fn exceptions_for_whole_directories_are_recognized() {
        for (exception, excluded) in [
            ("!src/gen", true),
            ("!src/gen/", true),
            ("!src/gen/**", true),
            ("!src/gen/*", true),
            ("!src/gen/**/*", true),
            ("!gen", true),
            ("!src/**", true),
            ("!**", true),
            ("!.", true),
            ("!*/gen/*", true),
            ("!*/*/*", true),
            ("!s*/**/*", true),
            ("!src/*/**", true),
            // Not the files directly in the directory.
            ("!src/gen/*/*", false),
            ("!src/gen/*/**", false),
            ("!src/gen/**/*/*", false),
            ("!*/*/*/*", false),
            ("!src/gen/[!a]*/**", false),
            ("!src/gen/a**", false),
            ("!src/gen/*.ts", false),
            ("!src/gen/**/*.ts", false),
            ("!src/gen/deep", false),
            ("!*.ts", false),
        ] {
            let inputs = inputs("", &["src", exception]).unwrap();
            assert_eq!(
                inputs.excludes_directory("src/gen"),
                excluded,
                "{exception}"
            );
        }
    }

    /// `src` on disk can be `Src` in the index.
    #[test]
    fn entries_ignore_case_where_the_disk_does_and_exceptions_do_not() {
        let patterns = ["src", "Lib/[A-C]*.ts", "\u{23a}/x.ts", "!src/gen"];
        let inputs = inputs_with("", &patterns, true).unwrap();
        for covered in [
            "Src/a.ts",
            "x/SRC/a.ts",
            "lib/Ab.ts",
            "LIB/bc.ts",
            "Src/gen/a.ts",
            // This letter has another length in lower case.
            "\u{2c65}/x.ts",
        ] {
            assert!(inputs.covers(covered), "{covered}");
        }
        for not_covered in ["src/gen/a.ts", "lib/d.ts"] {
            assert!(!inputs.covers(not_covered), "{not_covered}");
        }
        assert!(inputs.include[1].kind.reaches_into("lib"));
        assert!(!self::inputs("", &["src"]).unwrap().covers("Src/a.ts"));
    }

    #[test]
    fn patterns_without_a_certain_meaning_are_errors() {
        for (patterns, message) in [
            (&["/src"][..], "without a slash at the start"),
            (&["src", "!/src/gen/**"], "without a slash at the start"),
            (&["{src/gen,lib}/*.ts"], "one entry for each alternative"),
            (&["{../ui,src}/**"], "one entry for each alternative"),
            (&["@(src|lib/x)/*.ts"], "one entry for each alternative"),
            (&["src/*/../x.ts"], "`..` only works at the start"),
            (&["src/../x.ts"], "`..` only works at the start"),
            (
                &["../../../*.json"],
                "more than one file outside the repository",
            ),
            (&["../../.."], "more than one file outside the repository"),
            (
                &["src", "!../../../x/**"],
                "more than one file outside the repository",
            ),
            (&["!docs/**"], "no other entry selects files"),
            (&["src/{a.ts"], "unclosed"),
            (&["[a][b][c]/[d][e][f][g]"], "more than 6 pairs of brackets"),
            (&[""], "it is empty"),
            (&["src", "!"], "it is empty"),
            (&["src", "!!gen"], "write one `!`"),
        ] {
            let error = inputs(APP, patterns).unwrap_err();
            assert!(error.contains(message), "{patterns:?}: {error}");
        }
        let outside = inputs("", &["../shared/x.json"]).unwrap();
        let expected = std::path::absolute(Path::new("/no/such/shared/x.json")).unwrap();
        assert!(
            matches!(&outside.include[0].kind, Kind::Outside(file) if file == &expected),
            "expected {expected:?}, got {:?}",
            outside.include[0].kind
        );
    }

    #[test]
    fn ignored_directories_are_searched_when_a_pattern_reaches_them() {
        for (pattern, dir, reached, searched) in [
            ("dist/**/*.d.ts", "dist", true, true),
            ("dist/**/*.d.ts", "dist/types", true, true),
            ("dist/types/*.d.ts", "dist", true, true),
            ("dist/types/*.d.ts", "dist/js", false, false),
            ("packages/*/dist/**", "packages/ui/dist", true, true),
            ("packages/*/dist", "packages/ui/dist/deep", true, true),
            ("packages/*/dist", "packages/ui/build", false, false),
            ("**/*.ts", "build", true, true),
            ("packages", "packages/ui/dist", true, true),
            ("src/*.ts", "vendor", false, false),
            // Without a slash, only by name.
            ("*.ts", "build", false, false),
            ("tsconfig.json", "build", false, false),
            ("dist", "packages/ui/dist", true, true),
            ("{dist,src}", "dist", true, true),
            ("{dist,src}", "build", false, false),
            // Installed packages only by name.
            ("packages", "packages/ui/node_modules", true, false),
            ("**/*.ts", "node_modules", true, false),
            ("*", "node_modules", true, false),
            ("node_modules/@acme/**/*.d.ts", "node_modules", true, true),
            (
                "node_modules/@acme/x/*.json",
                "node_modules/@acme",
                true,
                true,
            ),
            (
                "packages/*/node_modules/x/*.json",
                "packages/ui/node_modules",
                true,
                true,
            ),
        ] {
            let kind = inputs("", &[pattern]).unwrap().include.remove(0).kind;
            assert_eq!(kind.reaches_into(dir), reached, "{pattern}: {dir}");
            assert_eq!(
                kind.searches_ignored(dir),
                searched,
                "{pattern} ignored: {dir}"
            );
        }
    }

    #[test]
    fn config_above_repo_root_normalizes_inside_and_outside_paths_accurately() {
        let root = Path::new("/workspace/parent/sub");
        let parent = Path::new("/workspace/parent");

        // Pattern entering the repository from a parent config matches files inside `sub`.
        let sub_file = Inputs::parse(root, parent, vec!["sub/src/a.ts".into()], false).unwrap();
        assert!(sub_file.covers("src/a.ts"));
        assert!(!sub_file.covers("src/b.ts"));

        // Naming the repo directory itself covers everything inside it.
        let whole_sub = Inputs::parse(root, parent, vec!["sub".into()], false).unwrap();
        assert!(whole_sub.covers("src/a.ts"));
        assert!(whole_sub.covers("a.ts"));

        // A single sibling file next to the parent config is Outside, never Inside.
        let sibling =
            Inputs::parse(root, parent, vec!["parent_shared.json".into()], false).unwrap();
        let expected_sibling =
            std::path::absolute(Path::new("/workspace/parent/parent_shared.json")).unwrap();
        assert!(
            matches!(&sibling.include[0].kind, Kind::Outside(p) if p == &expected_sibling),
            "expected {expected_sibling:?}, got {:?}",
            sibling.include[0].kind
        );
        assert!(!sibling.covers("parent_shared.json"));

        // `../a.ts` from `/workspace/parent` points to `/workspace/a.ts`, NEVER wrapping back
        // into `/workspace/parent/sub/a.ts`.
        let above_parent = Inputs::parse(root, parent, vec!["../a.ts".into()], false).unwrap();
        let expected_above = std::path::absolute(Path::new("/workspace/a.ts")).unwrap();
        assert!(
            matches!(&above_parent.include[0].kind, Kind::Outside(p) if p == &expected_above),
            "expected {expected_above:?}, got {:?}",
            above_parent.include[0].kind
        );
        assert!(!above_parent.covers("a.ts"));

        // Multi-file wildcards outside the repo are rejected.
        let err = Inputs::parse(root, parent, vec!["*.ts".into()], false).unwrap_err();
        assert!(
            err.to_string()
                .contains("more than one file outside the repository"),
            "{err}"
        );
    }

    #[test]
    fn normalize_lexical_preserves_consecutive_parent_dirs_and_anchors_missing_segments() {
        assert_eq!(
            normalize_lexical(Path::new("../../missing")),
            PathBuf::from("../../missing")
        );
        assert_eq!(
            normalize_lexical(Path::new("a/../../b")),
            PathBuf::from("../b")
        );
        assert_eq!(
            normalize_lexical(Path::new("/a/../../b")),
            PathBuf::from("/b")
        );

        let base = std::env::temp_dir().join(format!(
            "staged-inputs-missing-segment-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let missing_parent = base.join("missing").join("..");

        let parsed =
            Inputs::parse(&repo, &missing_parent, vec!["./shared.json".into()], false).unwrap();
        let expected_outside = resolve_path_preserving_symlinks(&base)
            .unwrap()
            .join("shared.json");
        assert!(
            matches!(&parsed.include[0].kind, Kind::Outside(p) if p.is_absolute() && p == &expected_outside),
            "expected absolute outside path {expected_outside:?}, got {:?}",
            parsed.include[0].kind
        );

        // Relative config directory containing a missing intermediate component (`missing/..`)
        // resolves against the same absolute coordinate system as `repo_root`.
        let cur = std::env::current_dir().unwrap();
        let rel_parsed =
            Inputs::parse(&cur, Path::new("missing/.."), vec!["src/**".into()], false).unwrap();
        assert!(rel_parsed.ambiguous_dir.is_none());
        assert!(rel_parsed.covers("src/lib.rs"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_prefix_is_resolved_before_collapsing_parent_dirs() {
        let base = std::env::temp_dir().join(format!(
            "staged-inputs-symlink-prefix-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let work = base.join("work");
        let repo = work.join("repo");
        let external = base.join("external");
        let external_pkg = external.join("pkg");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&external_pkg).unwrap();
        std::fs::write(work.join("shared.json"), "wrong\n").unwrap();
        std::fs::write(external.join("shared.json"), "right\n").unwrap();

        let link = work.join("link");
        std::os::unix::fs::symlink(&external_pkg, &link).unwrap();

        // `/work/link/../missing/..` must resolve `/work/link` -> `/external/pkg`, pop `pkg` to
        // `/external`, then cancel `missing/..` to `/external` (NOT lexically to `/work`).
        let dir = link.join("..").join("missing").join("..");
        let parsed = Inputs::parse(&repo, &dir, vec!["./shared.json".into()], false).unwrap();
        assert!(parsed.ambiguous_dir.is_none());
        let expected = std::fs::canonicalize(&external)
            .unwrap()
            .join("shared.json");
        assert!(
            matches!(&parsed.include[0].kind, Kind::Outside(p) if p == &expected),
            "expected {expected:?}, got {:?}",
            parsed.include[0].kind
        );

        // A broken symlink before `..` cannot be resolved safely and marks `ambiguous_dir`.
        let broken = work.join("broken_link");
        std::os::unix::fs::symlink(base.join("does-not-exist/pkg"), &broken).unwrap();
        let broken_dir = broken.join("..").join("missing").join("..");
        let ambiguous =
            Inputs::parse(&repo, &broken_dir, vec!["./shared.json".into()], false).unwrap();
        assert!(
            ambiguous.ambiguous_dir.is_some(),
            "broken symlink before `..` must mark inputs as ambiguous"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
