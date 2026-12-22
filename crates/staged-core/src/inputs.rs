//! The files that decide the result of a check, as the user declares them.
//!
//! A pattern that is misunderstood leads to a wrong skip. So there are only two kinds of patterns
//! ([`Kind`]), and one that is neither is an error in the config instead of a guess.

use std::path::{Path, PathBuf};

use crate::git::inspect::relative_slash_path;
use crate::glob::{GlobError, GlobPattern};
use crate::resolver::ResolveError;

/// The files that decide the result of a task that only reads. The task is skipped until one of
/// them changes; see [`CacheMode::Inputs`](crate::CacheMode::Inputs).
#[derive(Debug, Clone)]
pub struct Inputs {
    /// Directory that the patterns are relative to.
    pub(crate) dir: PathBuf,
    pub(crate) include: Vec<InputPattern>,
    exclude: Vec<InputPattern>,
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
    /// The directory at the start of the pattern, relative to the repository root. The empty name
    /// is the root.
    pub base: String,
    /// What matches below `base`. `None` stands for everything.
    rest: Option<Rest>,
}

#[derive(Debug, Clone)]
struct Rest {
    glob: GlobPattern,
    /// The same pattern, split at its slashes. `None` stands for any number of directories.
    segments: Vec<Option<GlobPattern>>,
    /// The pattern has no slash, so it matches a name in every directory, like in `files`.
    any_directory: bool,
}

impl Inputs {
    /// `patterns` are relative to `dir`, and mean the same as in
    /// [`FilePatterns::list`](crate::FilePatterns::list), with one addition: a pattern that
    /// matches a directory stands for everything in it.
    pub fn new(repo_root: &Path, dir: &Path, patterns: Vec<String>) -> Result<Self, ResolveError> {
        let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or(path.to_path_buf());
        let dir_in_repo = relative_slash_path(&canonical(dir), &canonical(repo_root));
        let mut inputs = Self {
            dir: repo_root.join(&dir_in_repo),
            include: Vec::new(),
            exclude: Vec::new(),
        };
        for text in patterns {
            // `!(a|b)` is an extended glob.
            let exception = text
                .strip_prefix('!')
                .filter(|pattern| !pattern.starts_with('('))
                .map(str::to_owned);
            let pattern = exception.as_deref().unwrap_or(&text);
            let kind = Kind::parse(repo_root, &inputs.dir, pattern)
                .map_err(|reason| invalid(&text, &reason))?;
            let list = if exception.is_some() {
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
    pub(crate) fn covers(&self, path: &str) -> bool {
        self.include.iter().any(|pattern| pattern.kind.covers(path)) && !self.is_exception(path)
    }

    pub(crate) fn is_exception(&self, path: &str) -> bool {
        self.exclude.iter().any(|pattern| pattern.kind.covers(path))
    }
}

fn invalid(pattern: &str, reason: &str) -> ResolveError {
    ResolveError::InvalidInput {
        pattern: pattern.to_owned(),
        reason: reason.to_owned(),
    }
}

impl Kind {
    fn parse(repo_root: &Path, dir: &Path, pattern: &str) -> Result<Self, String> {
        if pattern.starts_with('/') || Path::new(pattern).is_absolute() {
            return Err("write a path relative to the config, without a slash at the start".into());
        }
        if has_slash_in_group(pattern) {
            return Err("write one entry for each alternative that has a slash".into());
        }
        let mut parts: Vec<&str> = pattern
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect();
        // The start that names directories. A name with special characters counts as a name when
        // it exists, such as `app/[slug]`.
        let mut path = dir.to_path_buf();
        let mut fixed = 0;
        for part in &parts {
            if *part == ".." {
                path.pop();
            } else {
                let next = path.join(part);
                if !next.is_dir() {
                    break;
                }
                path = next;
            }
            fixed += 1;
        }
        let rest = parts.split_off(fixed);
        if rest.contains(&"..") {
            return Err("`..` only works at the start".into());
        }
        let base = match (repo_path(&path, repo_root), &rest[..]) {
            (Some(base), _) => base,
            (None, [name]) if !name.contains(SPECIAL_CHARACTERS) || path.join(name).is_file() => {
                return Ok(Self::Outside(path.join(name)));
            }
            (None, _) => return Err("it selects more than one file outside the repository".into()),
        };
        if rest.is_empty() {
            return Ok(Self::Inside(InputGlob { base, rest: None }));
        }

        // A file whose name looks like a glob, such as `[id].ts`.
        let is_name = rest.len() == 1 && path.join(rest[0]).is_file();
        let text = if is_name {
            escape(rest[0])
        } else {
            rest.join("/")
        };
        let any_directory = !pattern.contains('/');
        // A glob without a slash would match in every directory.
        let anchor = if any_directory { "" } else { "./" };
        let glob = GlobPattern::compile(&format!("{anchor}{text}"));
        let segments: Result<Vec<_>, GlobError> = text
            .split('/')
            .map(|part| {
                (!part.contains("**"))
                    .then(|| GlobPattern::compile(&format!("./{part}")))
                    .transpose()
            })
            .collect();
        Ok(Self::Inside(InputGlob {
            base,
            rest: Some(Rest {
                glob: glob.map_err(|error| error.to_string())?,
                segments: segments.map_err(|error| error.to_string())?,
                any_directory,
            }),
        }))
    }

    /// Whether the pattern selects this file, relative to the repository root.
    pub(crate) fn covers(&self, path: &str) -> bool {
        let Self::Inside(pattern) = self else {
            return false;
        };
        let Some(path) = inside(path, &pattern.base) else {
            return false;
        };
        let Some(rest) = &pattern.rest else {
            return true;
        };
        // The file, or a directory that contains it.
        let mut name = Some(path);
        while let Some(path) = name {
            if rest.glob.is_match(path) {
                return true;
            }
            name = path.rsplit_once('/').map(|(dir, _)| dir);
        }
        false
    }

    /// Whether the pattern can select a file in this directory, which Git lists without looking into
    /// it: one that is ignored, that is another repository, or that is a link. A name without a
    /// slash never does. It would search every build directory, and one submodule anywhere would
    /// stop `tsconfig.json` from working.
    pub(crate) fn reaches_into(&self, dir: &str) -> bool {
        let Self::Inside(pattern) = self else {
            return false;
        };
        if dir == pattern.base || inside(&pattern.base, dir).is_some() {
            return true;
        }
        let Some(dir) = inside(dir, &pattern.base) else {
            return false;
        };
        let Some(rest) = &pattern.rest else {
            return true;
        };
        if rest.any_directory {
            return false;
        }
        let mut segments = rest.segments.iter();
        for name in dir.split('/') {
            match segments.next() {
                Some(Some(glob)) if glob.is_match(name) => {}
                Some(Some(_)) => return false,
                // `**`, or the pattern matched a directory above this one.
                Some(None) | None => return true,
            }
        }
        true
    }

    /// The same for a directory that Git ignores. Installed packages only count when the pattern
    /// names them: there are too many, and an installation is noticed anyway.
    pub(crate) fn searches_ignored(&self, dir: &str) -> bool {
        let Self::Inside(pattern) = self else {
            return false;
        };
        let is_package = dir.split('/').any(|name| name == PACKAGES);
        self.reaches_into(dir) && (!is_package || pattern.names_packages())
    }
}

const PACKAGES: &str = "node_modules";

impl InputGlob {
    fn names_packages(&self) -> bool {
        // `*` matches the name too, but does not mean it.
        let means_packages = |glob: &GlobPattern| glob.is_match(PACKAGES) && !glob.is_match("a");
        let segments = self.rest.iter().flat_map(|rest| &rest.segments).flatten();
        self.base.split('/').any(|name| name == PACKAGES)
            || segments.into_iter().any(means_packages)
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

const SPECIAL_CHARACTERS: [char; 12] =
    ['*', '?', '[', ']', '{', '}', '(', ')', '!', '+', '@', '\\'];

fn escape(name: &str) -> String {
    let mut escaped = String::new();
    for c in name.chars() {
        if SPECIAL_CHARACTERS.contains(&c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// `path` relative to the repository root, or `None` when it is outside.
pub(crate) fn repo_path(path: &Path, repo_root: &Path) -> Option<String> {
    let rest = path.strip_prefix(repo_root).ok()?;
    let names: Vec<_> = rest
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    Some(names.join("/"))
}

/// `path` relative to `dir`, or `None` when it is not inside. The empty name is the root.
fn inside<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    if dir.is_empty() {
        return (!path.is_empty()).then_some(path);
    }
    path.strip_prefix(dir)?
        .strip_prefix('/')
        .filter(|rest| !rest.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Repo(PathBuf);

    impl Repo {
        /// A directory with these files, and a config directory in `packages/app`.
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("staged-inputs-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for file in [
                "root.json",
                "packages/app/tsconfig.json",
                "packages/app/src/a.ts",
                "packages/app/src/gen/g.ts",
                "packages/app/app/[slug]/page.ts",
                "packages/app/app/[id].ts",
                "packages/ui/src/b.ts",
            ] {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "").unwrap();
            }
            Self(root)
        }

        fn inputs(&self, dir: &str, patterns: &[&str]) -> Result<Inputs, String> {
            let patterns = patterns.iter().map(|pattern| (*pattern).to_owned());
            Inputs::new(&self.0, &self.0.join(dir), patterns.collect())
                .map_err(|error| error.to_string())
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn patterns_cover_the_files_that_they_name() {
        let repo = Repo::new("covers");
        let app = "packages/app";
        for (dir, pattern, covered, not_covered) in [
            // Without a slash, in every directory below the config, and nowhere else.
            (
                app,
                "tsconfig.json",
                "packages/app/tsconfig.json",
                "packages/ui/tsconfig.json",
            ),
            (
                app,
                "tsconfig.json",
                "packages/app/src/tsconfig.json",
                "packages/app/x.json",
            ),
            (
                app,
                "*.ts",
                "packages/app/src/deep/a.ts",
                "packages/ui/src/b.ts",
            ),
            (
                app,
                "*.{ts,css}",
                "packages/app/src/deep/a.css",
                "packages/app/src/a.js",
            ),
            // With a slash, from the config.
            (app, "./*.ts", "packages/app/a.ts", "packages/app/src/a.ts"),
            (
                app,
                "./tsconfig.json",
                "packages/app/tsconfig.json",
                "packages/app/src/tsconfig.json",
            ),
            (
                app,
                "src/*.ts",
                "packages/app/src/a.ts",
                "packages/app/src/deep/a.ts",
            ),
            (
                app,
                "src/**/*.ts",
                "packages/app/src/deep/a.ts",
                "packages/ui/src/a.ts",
            ),
            (
                app,
                "src/a.ts",
                "packages/app/src/a.ts",
                "packages/app/src/b.ts",
            ),
            // Through `..`, also back into the config's own directory.
            (
                app,
                "../../packages/**/*.ts",
                "packages/app/src/a.ts",
                "root.ts",
            ),
            (
                app,
                "../*/src/**/*.ts",
                "packages/app/src/a.ts",
                "packages/app/a.ts",
            ),
            (
                app,
                "../ui/**",
                "packages/ui/src/b.ts",
                "packages/app/src/a.ts",
            ),
            (app, "..", "packages/ui/src/b.ts", "root.json"),
            (app, "../..", "root.json", ""),
            (
                app,
                "../../root.json",
                "root.json",
                "packages/app/root.json",
            ),
            // A directory stands for everything in it, also when a glob matches it.
            (
                app,
                "src",
                "packages/app/src/deep/x.css",
                "packages/app/srcs/x.css",
            ),
            (app, "src/", "packages/app/src/x.css", "packages/app/x.css"),
            (
                "",
                "packages/*/src",
                "packages/ui/src/deep/b.css",
                "packages/ui/b.css",
            ),
            (
                "",
                "packages/{app,ui}/src",
                "packages/ui/src/deep/b.css",
                "packages/ui/b.css",
            ),
            // Names with special characters that exist.
            (
                app,
                "app/[slug]",
                "packages/app/app/[slug]/x.ts",
                "packages/app/app/s/x.ts",
            ),
            (
                app,
                "app/[slug]/page.ts",
                "packages/app/app/[slug]/page.ts",
                "packages/app/app/s/page.ts",
            ),
            (
                app,
                "app/[slug]/*.ts",
                "packages/app/app/[slug]/x.ts",
                "packages/app/app/s/x.ts",
            ),
            (
                app,
                "app/[id].ts",
                "packages/app/app/[id].ts",
                "packages/app/app/i.ts",
            ),
        ] {
            let inputs = repo.inputs(dir, &[pattern]).unwrap();
            assert!(inputs.covers(covered), "{pattern}: {covered}, {inputs:?}");
            assert!(
                !inputs.covers(not_covered),
                "{pattern}: {not_covered}, {inputs:?}"
            );
        }
    }

    #[test]
    fn exceptions_apply_to_every_pattern() {
        let repo = Repo::new("exceptions");
        let patterns = ["src", "*.json", "!*.test.ts", "!src/gen"];
        let inputs = repo.inputs("packages/app", &patterns).unwrap();
        assert!(inputs.covers("packages/app/src/a.ts"));
        assert!(inputs.covers("packages/app/src/deep/x.json"));
        assert!(!inputs.covers("packages/app/src/deep/a.test.ts"));
        assert!(!inputs.covers("packages/app/src/gen/deep/a.ts"));
    }

    #[test]
    fn patterns_without_a_certain_meaning_are_errors() {
        let repo = Repo::new("errors");
        for (patterns, message) in [
            (&["/src"][..], "without a slash at the start"),
            (&["src", "!/src/gen/**"], "without a slash at the start"),
            (&["{src/gen,lib}/*.ts"], "one entry for each alternative"),
            (&["{../ui,src}/**"], "one entry for each alternative"),
            (&["@(src|lib/x)/*.ts"], "one entry for each alternative"),
            (&["src/*/../x.ts"], "`..` only works at the start"),
            (
                &["../../../*.json"],
                "more than one file outside the repository",
            ),
            (
                &["src", "!../../../x/**"],
                "more than one file outside the repository",
            ),
            (&["!docs/**"], "no other entry selects files"),
            (&["src/{a.ts"], "unclosed"),
        ] {
            let error = repo.inputs("packages/app", patterns).unwrap_err();
            assert!(error.contains(message), "{patterns:?}: {error}");
        }
        let outside = repo.inputs("", &["../shared.json"]).unwrap();
        let expected = repo.0.parent().unwrap().join("shared.json");
        assert!(matches!(&outside.include[0].kind, Kind::Outside(file) if *file == expected));
    }

    #[test]
    fn ignored_directories_are_searched_when_a_pattern_reaches_them() {
        let repo = Repo::new("reaches");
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
            // Not in every build directory.
            ("*.ts", "build", false, false),
            ("tsconfig.json", "build", false, false),
            // Installed packages only by name.
            ("packages", "packages/ui/node_modules", true, false),
            ("**/*.ts", "node_modules", true, false),
            ("node_modules/@acme/**/*.d.ts", "node_modules", true, true),
            (
                "packages/*/node_modules/x/*.json",
                "packages/ui/node_modules",
                true,
                true,
            ),
        ] {
            let kind = repo.inputs("", &[pattern]).unwrap().include.remove(0).kind;
            assert_eq!(kind.reaches_into(dir), reached, "{pattern}: {dir}");
            assert_eq!(
                kind.searches_ignored(dir),
                searched,
                "{pattern} ignored: {dir}"
            );
        }
    }
}
