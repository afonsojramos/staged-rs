//! Finds and reads every file in a directory of the repository that has the name of a config, like
//! `git ls-files --cached --others --exclude-standard`.
//!
//! With 50,000 files, Git needs 50 ms for that, which is as long as the rest of the run. It reads
//! one directory after the other to find the files that it does not track. So this only asks for the
//! tracked files, reads their directories in several threads, and then asks Git about what is left.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};

use staged_core::__private::relative_slash_path;

use crate::config::{CANDIDATE_FILES, ConfigError, ConfigFile, Content, LoadOptions};
use crate::git;

type Listed = Result<Vec<Arc<ConfigFile>>, String>;

/// The files in a directory. To find them can take longer than to read the status, so it starts
/// early, next to other work of the run.
#[derive(Default)]
pub struct Listing {
    thread: Mutex<Option<JoinHandle<Listed>>>,
    files: OnceLock<Listed>,
    stop: Arc<AtomicBool>,
}

impl Listing {
    /// `dir` has to be in the working tree with this `root`.
    pub fn start(&self, root: PathBuf, dir: PathBuf, options: LoadOptions) {
        self.stop.store(false, Ordering::Release);
        let stop = Arc::clone(&self.stop);
        let thread = thread::spawn(move || list(&root, &dir, &options, &stop));
        *self.thread.lock().unwrap_or_else(PoisonError::into_inner) = Some(thread);
    }

    pub fn files(
        &self,
        root: &Path,
        dir: &Path,
        options: &LoadOptions,
    ) -> Result<&[Arc<ConfigFile>], String> {
        self.files
            .get_or_init(|| {
                let thread = self
                    .thread
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                match thread.map(JoinHandle::join) {
                    Some(Ok(files)) => files,
                    _ => list(root, dir, options, &AtomicBool::new(false)),
                }
            })
            .as_deref()
            .map_err(Clone::clone)
    }

    /// Stop any background listing thread and wait for it to finish before releasing the repo lock.
    pub fn stop_and_join(&self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = thread.join();
        }
    }
}

impl Drop for Listing {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn is_stopped(stop: &AtomicBool, options: &LoadOptions) -> bool {
    stop.load(Ordering::Acquire) || options.cancel.is_cancelled()
}

/// Git runs in `root`, because a hook can get paths in its environment that are relative to it.
fn list(root: &Path, dir: &Path, options: &LoadOptions, stop: &AtomicBool) -> Listed {
    if is_stopped(stop, options) {
        return Ok(Vec::new());
    }
    // Without a name in UTF-8, look everywhere.
    let within = match dir.strip_prefix(root).ok().and_then(Path::to_str) {
        None | Some("") => String::new(),
        Some(_) => relative_slash_path(dir, root),
    };
    let only_within: &[&str] = if within.is_empty() { &[] } else { &[&within] };
    let args = [&["ls-files", "-z", "-t", "--cached", "--"], only_within].concat();
    let output = match git::run_cancellable(root, &args, stop, &options.cancel) {
        Ok(output) => output,
        Err(_) if is_stopped(stop, options) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if is_stopped(stop, options) {
        return Ok(Vec::new());
    }
    let output = String::from_utf8_lossy(&output);
    let tracked = Tracked::new(&output, &within);
    let Found {
        mut files,
        mut unknown,
        mut is_complete,
    } = tracked.read(root, options, stop);
    if is_stopped(stop, options) {
        return Ok(Vec::new());
    }
    // Most of them, such as `node_modules`.
    match git::ignored_cancellable(root, &unknown, stop, &options.cancel) {
        Ok(ignored) => unknown.retain(|path| !ignored.contains(path)),
        Err(_) if is_stopped(stop, options) => return Ok(Vec::new()),
        // For example when a link replaced a directory.
        Err(_) => is_complete = false,
    }
    if is_stopped(stop, options) {
        return Ok(Vec::new());
    }
    // The length of a command line has a limit.
    is_complete &= unknown.len() <= 100;
    if is_complete && unknown.is_empty() {
        return Ok(files);
    }
    let mut args = vec!["ls-files", "-z", "--others", "--exclude-standard", "--"];
    if is_complete {
        args.extend(unknown.iter().map(String::as_str));
    } else {
        args.extend(only_within);
    }
    let output = match git::run_cancellable(root, &args, stop, &options.cancel) {
        Ok(output) => output,
        Err(_) if is_stopped(stop, options) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let output = String::from_utf8_lossy(&output);
    for path in entries(&output).filter(|path| is_candidate(split(path).1)) {
        if is_stopped(stop, options) {
            return Ok(Vec::new());
        }
        files.extend(read_file(root, path, options));
    }
    Ok(files)
}

fn entries(output: &str) -> impl Iterator<Item = &str> {
    output.split('\0').filter(|entry| !entry.is_empty())
}

/// The directory and the name of a file.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn is_candidate(name: &str) -> bool {
    // Nearly all files have another first letter, and there can be many.
    let first = name.as_bytes().first();
    first.is_some_and(|byte| b".lps".contains(byte)) && CANDIDATE_FILES.contains(&name)
}

/// `None` when the file is not on disk, for example in a sparse checkout.
fn read_file(root: &Path, path: &str, options: &LoadOptions) -> Option<Arc<ConfigFile>> {
    let on_disk = root.join(path);
    if on_disk.is_file() {
        return Some(Arc::new(ConfigFile::read(on_disk, options)));
    }
    // This stands for bytes that are not UTF-8.
    path.contains(char::REPLACEMENT_CHARACTER).then(|| {
        let message = "the name of its directory is not UTF-8".to_owned();
        Arc::new(ConfigFile {
            path: on_disk.clone(),
            is_lint_staged: false,
            content: Content::Broken(ConfigError::Unreadable {
                path: on_disk,
                message,
            }),
        })
    })
}

/// The files that Git tracks, relative to the root.
struct Tracked<'a> {
    /// Sorted, as in the index.
    files: Vec<&'a str>,
    configs: Vec<&'a str>,
    /// Where they are, up to the directory of the listing.
    directories: HashSet<&'a str>,
}

struct Found {
    files: Vec<Arc<ConfigFile>>,
    /// Other files with the name of a config, and directories without a tracked file.
    unknown: Vec<String>,
    /// Whether nothing else can be missing.
    is_complete: bool,
}

impl<'a> Tracked<'a> {
    fn new(output: &'a str, within: &'a str) -> Self {
        let mut tracked = Self {
            files: Vec::new(),
            configs: Vec::new(),
            directories: HashSet::from([within]),
        };
        let mut previous = within;
        for entry in entries(output) {
            let (Some(state), Some(file)) = (entry.get(..1), entry.get(2..)) else {
                continue;
            };
            tracked.files.push(file);
            // `S` stands for `git update-index --skip-worktree`, which a sparse checkout uses too.
            let (mut directory, name) = split(file);
            if state != "S" && is_candidate(name) {
                tracked.configs.push(file);
            }
            // A file can also have the path of the directory of the listing.
            if directory == previous || file == within {
                continue;
            }
            previous = directory;
            while tracked.directories.insert(directory) {
                directory = split(directory).0;
            }
        }
        // Once for each version of a file with conflicts.
        tracked.configs.dedup();
        tracked
    }

    /// Reads the tracked configs, and looks for other files in the directories.
    fn read(&self, root: &Path, options: &LoadOptions, stop: &AtomicBool) -> Found {
        const AT_ONCE: usize = 32;
        let directories: Vec<&str> = self.directories.iter().copied().collect();
        let work = directories.len() + self.configs.len();
        let threads = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(work.div_ceil(AT_ONCE))
            .min(16);
        let next = AtomicUsize::new(0);
        let read = || {
            let mut found = Found {
                files: Vec::new(),
                unknown: Vec::new(),
                is_complete: true,
            };
            loop {
                if is_stopped(stop, options) {
                    return found;
                }
                let start = next.fetch_add(AT_ONCE, Ordering::Relaxed);
                if start >= work {
                    return found;
                }
                for at in start..work.min(start + AT_ONCE) {
                    if is_stopped(stop, options) {
                        return found;
                    }
                    if let Some(directory) = directories.get(at) {
                        self.read_directory(root, directory, &mut found);
                    } else {
                        let path = self.configs[at - directories.len()];
                        found.files.extend(read_file(root, path, options));
                    }
                }
            }
        };
        thread::scope(|scope| {
            let others: Vec<_> = (1..threads).map(|_| scope.spawn(read)).collect();
            let mut all = read();
            for other in others {
                let found = other.join().expect("does not panic");
                all.files.extend(found.files);
                all.unknown.extend(found.unknown);
                all.is_complete &= found.is_complete;
            }
            all
        })
    }

    /// Git cannot list what is in a directory that nobody can read either.
    fn read_directory(&self, root: &Path, directory: &str, found: &mut Found) {
        // Joined with an empty path, `root` would get a separator at the end.
        let read = if directory.is_empty() {
            fs::read_dir(root)
        } else {
            fs::read_dir(root.join(directory))
        };
        for entry in read.into_iter().flatten().flatten() {
            let name = entry.file_name();
            let is_directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
            let Some(name) = name.to_str() else {
                found.is_complete &= !is_directory;
                continue;
            };
            if name == ".git" || !(is_directory || is_candidate(name)) {
                continue;
            }
            let path = if directory.is_empty() {
                name.to_owned()
            } else {
                format!("{directory}/{name}")
            };
            let is_known = if is_directory {
                self.directories.contains(path.as_str())
            } else {
                self.files.binary_search(&path.as_str()).is_ok()
            };
            if !is_known {
                found.unknown.push(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::process::Command;

    use super::*;

    struct Repo(PathBuf);

    impl Repo {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("staged-listing-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let repo = Self(root);
            repo.git(&["init", "-q"]);
            repo.git(&["config", "user.name", "Test"]);
            repo.git(&["config", "user.email", "test@example.com"]);
            repo
        }

        fn git(&self, args: &[&str]) {
            let status = Command::new("git")
                .current_dir(&self.0)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }

        fn write(&self, paths: &[&str]) {
            for path in paths {
                let path = self.0.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, "{}").unwrap();
            }
        }

        /// What this module lists, and what Git lists, relative to `dir`.
        fn both(&self, dir: &str) -> [BTreeSet<String>; 2] {
            let dir = if dir.is_empty() {
                self.0.clone()
            } else {
                self.0.join(dir)
            };
            let all = ["-z", "-t", "--cached", "--others", "--exclude-standard"];
            let output = git::run(&dir, &[&["ls-files"], &all[..]].concat()).unwrap();
            let theirs = entries(&String::from_utf8_lossy(&output))
                .filter(|entry| !entry.starts_with('S'))
                .map(|entry| entry[2..].to_owned())
                .filter(|path| is_candidate(split(path).1))
                .filter(|path| dir.join(path).is_file())
                .collect();
            let options = LoadOptions {
                cancel: staged_core::CancelToken::new(),
                quiet: true,
                check: false,
                package_types: crate::js_text::PackageTypeCache::default(),
                warnings: Arc::new(crate::reporter::WarningSink::default()),
            };
            let ours = list(&self.0, &dir, &options, &AtomicBool::new(false))
                .unwrap()
                .iter()
                .map(|file| {
                    let path = file.path.strip_prefix(&dir).unwrap();
                    path.to_str().unwrap().replace('\\', "/")
                })
                .collect();
            [ours, theirs]
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn no_name_of_a_config_has_another_first_letter() {
        for name in CANDIDATE_FILES {
            assert!(is_candidate(name), "{name}");
        }
    }

    #[test]
    fn finds_the_same_files_as_git() {
        let repo = Repo::new("same");
        repo.write(&[
            "package.json",
            "a/staged.json",
            "a/b/c/package.json",
            "a/skipped/staged.json",
            "a/gone/staged.json",
            "a/other.txt",
            "a-b/package.json",
            "forced/staged.json",
        ]);
        repo.git(&["add", "."]);
        repo.git(&["update-index", "--skip-worktree", "a/skipped/staged.json"]);
        fs::remove_file(repo.0.join("a/gone/staged.json")).unwrap();
        fs::write(
            repo.0.join(".gitignore"),
            "node_modules\n/forced/\nignored.*\n/a/personal/*\n!/a/personal/staged.json\n",
        )
        .unwrap();
        repo.write(&[
            // Next to tracked files.
            "staged.toml",
            "a/b/c/.lintstagedrc.json",
            "a/b/.stagedrc",
            "a/skipped/package.json",
            // In new directories.
            "new/staged.json",
            "a/new/deep/er/.lintstagedrc.yml",
            "a/personal/staged.json",
            "a/personal/package.json",
            // Ignored.
            "node_modules/x/package.json",
            "a/b/node_modules/package.json",
            "new/node_modules/x/package.json",
            "forced/package.json",
            // Not a config.
            "a/staged.txt",
            "new/package.lock",
        ]);
        let nested = repo.0.join("nested");
        fs::create_dir_all(&nested).unwrap();
        repo.git(&["init", "-q", "nested"]);
        repo.write(&["nested/package.json"]);

        let [ours, theirs] = repo.both("");
        assert_eq!(ours, theirs);
        assert_eq!(ours.len(), 12, "{ours:?}");
        for dir in ["a", "a/b", "new", "a/personal"] {
            let [ours, theirs] = repo.both(dir);
            assert_eq!(ours, theirs, "{dir}");
            assert!(!ours.is_empty(), "{dir}");
        }
        for dir in ["a/b/node_modules", "a/gone"] {
            let [ours, theirs] = repo.both(dir);
            assert_eq!(ours, theirs, "{dir}");
        }
    }

    #[test]
    fn a_directory_can_have_the_name_of_a_tracked_file() {
        let repo = Repo::new("replaced");
        repo.write(&["a", "b/x.ts"]);
        repo.git(&["add", "."]);
        fs::remove_file(repo.0.join("a")).unwrap();
        repo.write(&["a/staged.json", "a/deep/package.json"]);
        for dir in ["", "a"] {
            let [ours, theirs] = repo.both(dir);
            assert_eq!(ours, theirs, "{dir}");
            assert_eq!(ours.len(), 2, "{ours:?}");
        }
    }

    #[test]
    fn a_submodule_has_its_own_files() {
        let inner = Repo::new("inner");
        inner.write(&["package.json", "a/package.json"]);
        inner.git(&["add", "."]);
        inner.git(&["commit", "-q", "-m", "init"]);
        let repo = Repo::new("outer");
        repo.write(&["package.json"]);
        let url = inner.0.to_str().unwrap();
        let add = ["submodule", "--quiet", "add", url, "libs/inner"];
        repo.git(&[&["-c", "protocol.file.allow=always"], &add[..]].concat());
        repo.git(&["add", "."]);
        assert!(repo.0.join("libs/inner/a/package.json").is_file());
        for dir in ["", "libs"] {
            let [ours, theirs] = repo.both(dir);
            assert_eq!(ours, theirs, "{dir}");
        }
    }

    /// Git tracks a file in a directory that nobody can list, but that anyone can use.
    #[cfg(unix)]
    #[test]
    fn a_tracked_config_does_not_need_a_directory_listing() {
        use std::os::unix::fs::PermissionsExt;
        let repo = Repo::new("unlisted");
        repo.write(&["a/staged.json"]);
        repo.git(&["add", "."]);
        let mode = |mode| fs::Permissions::from_mode(mode);
        fs::set_permissions(repo.0.join("a"), mode(0o111)).unwrap();
        let [ours, theirs] = repo.both("");
        fs::set_permissions(repo.0.join("a"), mode(0o755)).unwrap();
        assert_eq!(ours, theirs);
        assert_eq!(ours.len(), 1);
    }

    #[test]
    fn finds_files_in_many_new_directories() {
        let repo = Repo::new("many");
        repo.write(&["package.json"]);
        repo.git(&["add", "."]);
        let new: Vec<String> = (0..150).map(|at| format!("new{at}/staged.json")).collect();
        repo.write(&new.iter().map(String::as_str).collect::<Vec<_>>());
        let [ours, theirs] = repo.both("");
        assert_eq!(ours, theirs);
        assert_eq!(ours.len(), 151);
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_a_link_that_replaced_a_directory() {
        let repo = Repo::new("link");
        repo.write(&["a/x.ts", "b/x.ts", "b/staged.json"]);
        repo.git(&["add", "a", "b/x.ts"]);
        fs::remove_dir_all(repo.0.join("a")).unwrap();
        std::os::unix::fs::symlink("b", repo.0.join("a")).unwrap();
        let [ours, theirs] = repo.both("");
        assert_eq!(ours, theirs);
        assert_eq!(ours.len(), 1, "{ours:?}");
    }
}
