use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use staged_core::{
    Access, CallbackResult, CancelToken, CommandResolver, CommandSpec, FilePatterns, Inputs,
    ProcessTree, ResolveContext, ResolveError, ResolvedTask, StagedFile, TaskAction, TaskCallback,
};

use crate::config::{ConfigError, ConfigRules, GIT_ADD_WARNING, LoadOptions, LoadedConfig};

/// File extensions evaluated via the on-demand Node.js bridge.
pub fn is_js_config_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "js" | "mjs" | "cjs" | "ts" | "mts" | "cts"
        )
    })
}

/// TypeScript config extensions that require native type stripping when executed in Node.js.
pub(crate) fn is_ts_config_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "ts" | "mts" | "cts"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TsNodeMode {
    Native,
    ExperimentalFlag,
    Unsupported,
}

fn parse_node_version(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// Node.js strips TypeScript types by default starting in 22.18.0 and 23.6.0 (and all 24.x+).
/// Releases 22.6..=22.17 and 23.0..=23.5 need `--experimental-strip-types`. Older releases cannot
/// import `.ts` files directly.
fn ts_node_mode((major, minor): (u32, u32)) -> TsNodeMode {
    match (major, minor) {
        (24.., _) | (23, 6..) | (22, 18..) => TsNodeMode::Native,
        (23, 0..=5) | (22, 6..=17) => TsNodeMode::ExperimentalFlag,
        _ => TsNodeMode::Unsupported,
    }
}

const NODE_VERSION_TIMEOUT: Duration = Duration::from_secs(5);

fn probe_node_version(cancel: &CancelToken) -> Result<Option<(u32, u32)>, String> {
    probe_node_version_with(OsStr::new("node"), NODE_VERSION_TIMEOUT, cancel)
}

/// Run `<program> --version` in a cancellable, time-bounded [`ProcessTree`] so a stalled Node
/// launcher never blocks rollback after cancellation.
fn probe_node_version_with(
    program: &OsStr,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<Option<(u32, u32)>, String> {
    if cancel.is_cancelled() {
        return Err("interrupted while checking Node.js version".to_owned());
    }
    let mut command = Command::new(program);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut tree) = ProcessTree::spawn(&mut command) else {
        return Ok(None);
    };
    let stdout = tree.child().stdout.take();
    let started = Instant::now();

    thread::scope(|scope| {
        let mut tree = tree;
        let out_handle = scope.spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut reader) = stdout {
                let mut chunk = [0u8; 256];
                while buf.len() < 1024 {
                    match reader.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let keep = n.min(1024 - buf.len());
                            buf.extend_from_slice(&chunk[..keep]);
                        }
                    }
                }
            }
            buf
        });

        let status = loop {
            match tree.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(_) => {
                    let _ = tree.kill();
                    return Ok(None);
                }
            }
            if cancel.is_cancelled() {
                let _ = tree.kill();
                return Err("interrupted while checking Node.js version".to_owned());
            }
            if started.elapsed() >= timeout {
                let _ = tree.kill();
                return Err("timed out while checking `node --version`".to_owned());
            }
            thread::sleep(Duration::from_millis(10));
        };

        let bytes = out_handle.join().unwrap_or_default();
        if !status.success() {
            return Ok(None);
        }
        Ok(parse_node_version(&String::from_utf8_lossy(&bytes)))
    })
}

/// Strip Windows verbatim path prefixes (`\\?\` and `\\?\UNC\`) returned by `fs::canonicalize`
/// so Node's `pathToFileURL`, `current_dir`, and cross-path component comparisons stay consistent.
pub(crate) fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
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

/// Canonicalize `path` (falling back to `path` if missing) and strip any Windows verbatim prefix
/// so every path compared via `relative_slash_path` or passed to child processes shares one form.
pub(crate) fn canonicalize_clean(path: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_windows_verbatim_prefix(&canonical)
}

/// Embedded Node.js helper that loads `.lintstagedrc.{js,mjs,cjs,ts,mts,cts}`,
/// `lint-staged.config.*`, and `staged.config.*` files, and calls their functions. Like
/// lint-staged, one process loads all configs.
const JS_BRIDGE_SCRIPT: &str = r"
import { pathToFileURL } from 'node:url';
import { createInterface } from 'node:readline';
import { Readable } from 'node:stream';
import { format, inspect } from 'node:util';

// Isolate the JSON-RPC protocol channel from user code (`console.log`, `process.stdout.write`,
// `process.stdin.pause`).
const protoWrite = process.stdout.write.bind(process.stdout);
process.stdout.write = process.stderr.write.bind(process.stderr);
const protoIn = process.stdin;
Object.defineProperty(process, 'stdin', { configurable: true, value: Readable.from([]) });

// A program that a config starts can write to the same pipe, and leave a line open.
function send(msg) {
  protoWrite('\n' + JSON.stringify(msg) + '\n');
}

const preferCheck = process.argv[1] === 'check';
const INCORRECT_BRACES = /(?<![\\$])(\{)(?:(?!(?<!\\),|\.\.|\{|\}).)*?(?<!\\)(\})/g;
const DOUBLE_BRACES = /(?<![\\$])\{\{[^}{]*\}\}/g;

function fixBraces(pattern) {
  let output = `${pattern}`;
  let match = INCORRECT_BRACES.exec(output);
  while (match) {
    output = output.replace(match[0], match[0].replace('{', '').replace('}', ''));
    INCORRECT_BRACES.lastIndex = 0;
    match = INCORRECT_BRACES.exec(output);
  }
  output = output.replace(DOUBLE_BRACES, (m) => m.slice(1, -1));
  return output;
}

function isTaskObject(v) {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function isSequentialTasks(commands, depth = 0, allowFunctions = true) {
  if (Array.isArray(commands)) {
    return depth < 2 && commands.every((c) => isSequentialTasks(c, depth + 1, allowFunctions));
  }
  return typeof commands === 'string' || (allowFunctions && typeof commands === 'function');
}

function containsFunction(v) {
  return Array.isArray(v) ? v.some(containsFunction) : typeof v === 'function';
}

function actionsOf(entry) {
  return Array.isArray(entry) ? entry.flatMap(actionsOf) : [entry];
}

async function prepare(commands, files, maxArgLength, passFiles, depth = 0) {
  const isFn = typeof commands === 'function';
  const resolved = isFn ? await commands([...files]) : commands;
  if (!isSequentialTasks(resolved, depth, !isFn)) {
    throw new Error(
      `Invalid value for '${isFn ? '[Function]' : '[Commands]'}': ${inspect(resolved)}. Commands must be strings, with at most one nested array.`
    );
  }
  if (Array.isArray(commands)) {
    const children = await Promise.all(
      commands.map((c) => prepare(c, files, maxArgLength, passFiles, depth + 1))
    );
    return [children.flat()];
  }
  const toAction = (cmd) =>
    Array.isArray(cmd) ? cmd.map(toAction) : { command: String(cmd), append_files: !isFn && passFiles };
  const prepared = toAction(resolved);
  const fits = (entry) =>
    Array.isArray(entry) ? entry.every(fits) : (entry.command?.length ?? 0) <= maxArgLength;
  if (!isFn || files.length <= 1 || fits(prepared)) {
    return [prepared];
  }
  const mid = Math.ceil(files.length / 2);
  const halves = await Promise.all([
    prepare(commands, files.slice(0, mid), maxArgLength, passFiles, depth),
    prepare(commands, files.slice(mid), maxArgLength, passFiles, depth),
  ]);
  return halves.flat();
}

function fail(error) {
  throw new Error(error);
}

const messageOf = (err) => (err instanceof Error ? err.message : String(err));

const configs = new Map();

// lint-staged ignores a config that is `unreadable`, and fails when another one is wrong.
async function load({ req_id, path }) {
  let unreadable = true;
  try {
    let { default: exported } = await import(pathToFileURL(path).href);
    if (
      exported &&
      typeof exported === 'object' &&
      exported.__esModule &&
      Object.prototype.hasOwnProperty.call(exported, 'default')
    ) {
      exported = exported.default;
    }
    const raw = await exported;
    if (!raw) fail('it has no default export');
    unreadable = false;
    const config = describe(raw);
    configs.set(req_id, config);
    const { rules, tasks, warnings } = config;
    return { ok: true, rules, warnings, needs_worker: rules.some((r) => r.dynamic) || tasks.length > 0 };
  } catch (err) {
    return { ok: false, unreadable, error: messageOf(err) };
  }
}

function describe(raw) {
  if (typeof raw !== 'object' && typeof raw !== 'function') {
    fail('configuration should be an object or a function');
  }

  const entries = typeof raw === 'function' ? [['*', raw]] : Object.entries(raw);
  if (entries.length === 0) {
    fail('configuration is empty');
  }

  const listsFiles = typeof raw.files === 'string' || Array.isArray(raw.files);
  if (listsFiles && ['fix', 'check', 'task'].some((option) => option in raw)) {
    fail('a rule with `files` needs a name, for example `lint: { files, fix }`');
  }

  const rules = [];
  const values = [];
  const tasks = [];
  const warnings = [];
  let usesGitAdd = false;

  function checked(pattern) {
    const fixed = fixBraces(pattern);
    if (fixed !== pattern) {
      warnings.push(`⚠ Detected incorrect braces with only single value: \`${pattern}\`. Reformatted as: \`${fixed}\``);
    }
    return fixed;
  }

  function strings(value) {
    // `Array.from` turns holes into `undefined`, which `every` would skip.
    const list = Array.isArray(value) ? Array.from(value) : [value];
    return list.every((entry) => typeof entry === 'string') ? list : null;
  }

  const NAMED_RULE_OPTIONS = ['files', 'fix', 'check', 'passFiles', 'inputs'];

  // `null` when the value is not something to run.
  function kindOf(value) {
    if (isTaskObject(value)) {
      return typeof value.title === 'string' && typeof value.task === 'function' ? 'task' : null;
    }
    if (!isSequentialTasks(value)) return null;
    return containsFunction(value) ? 'function' : 'command';
  }

  function isEmpty(value) {
    const isBlank = (entry) =>
      Array.isArray(entry) ? entry.every(isBlank) : typeof entry === 'string' && !entry.trim();
    return value === undefined || value === null || (isSequentialTasks(value) && isBlank(value));
  }

  // `{ files, fix, check, passFiles, inputs }`: the key is a name, and the rule says what it does.
  function namedRule(name, rule) {
    if ('task' in rule) {
      fail(`rule \`${name}\` has \`files\`, so its \`task\` belongs in \`fix\` or \`check\``);
    }
    const unknown = Object.keys(rule).find((key) => !NAMED_RULE_OPTIONS.includes(key));
    if (unknown !== undefined) {
      fail(`unknown option \`${unknown}\` in rule \`${name}\`, expected one of ${NAMED_RULE_OPTIONS.map((key) => `\`${key}\``).join(', ')}`);
    }
    const files = strings(rule.files);
    if (!files || files.length === 0) {
      fail(`\`files\` in rule \`${name}\` must be a glob or a list of globs`);
    }
    const inputs = strings(rule.inputs ?? []);
    if (!inputs) fail(`\`inputs\` in rule \`${name}\` must be a glob or a list of globs`);
    if (rule.passFiles !== undefined && typeof rule.passFiles !== 'boolean') {
      fail(`\`passFiles\` in rule \`${name}\` must be true or false`);
    }
    const sides = ['fix', 'check'].filter((side) => !isEmpty(rule[side]));
    const wrong = sides.find((side) => kindOf(rule[side]) === null);
    if (wrong) {
      fail(`\`${wrong}\` in rule \`${name}\` must be a command, a list of commands, a function, or { title, task }`);
    }
    if (sides.length === 0) fail(`rule \`${name}\` needs a \`fix\` or a \`check\` command`);
    if (inputs.length > 0 && !sides.includes('check')) {
      fail(`rule \`${name}\` has \`inputs\`, but no \`check\` command to skip. A fixer always runs`);
    }
    if (preferCheck && !sides.includes('check')) {
      warnings.push(`⚠ Rule \`${name}\` has no \`check\` command, so \`--check\` runs its \`fix\` command.`);
    }
    const access = preferCheck ? sides.at(-1) : sides[0];
    return {
      value: rule[access],
      about: {
        label: name,
        files: files.map(checked),
        access,
        inputs: inputs.map(checked),
        pass_files: rule.passFiles ?? true,
      },
    };
  }

  for (const [key, entry] of entries) {
    if (key === '$schema') continue;
    const isNamed = isTaskObject(entry) && 'files' in entry;
    const { value, about } = isNamed
      ? namedRule(key, entry)
      : { value: entry, about: { label: checked(key), files: [], access: null, inputs: [], pass_files: true } };
    const kind = kindOf(value);
    if (kind === null) {
      fail(isTaskObject(value)
        ? `the value for '${key}' must be a rule with \`files\`, or a function task with string 'title' and function 'task'`
        : `invalid value for pattern '${key}'`);
    }
    values.push(value);
    if (kind === 'function') {
      rules.push({ ...about, dynamic: true, steps: [] });
    } else if (kind === 'task') {
      const id = tasks.length;
      tasks.push(value);
      rules.push({ ...about, dynamic: false, steps: [[{ task_id: id, title: value.title }]] });
    } else {
      const list = Array.isArray(value) ? value : [value];
      const append_files = about.pass_files;
      const steps = list.map((commands) =>
        (Array.isArray(commands) ? commands : [commands]).map((cmd) => ({ command: String(cmd), append_files }))
      );
      if (steps.some((step) => step.some((a) => a.command?.includes('git add')))) {
        usesGitAdd = true;
      }
      rules.push({ ...about, dynamic: false, steps });
    }
  }
  if (rules.length === 0) {
    fail('configuration is empty');
  }

  if (usesGitAdd) {
    warnings.push('⚠ Some of your tasks use `git add` command. Please remove it from the config since all modifications made by tasks will be automatically added to the git commit index.');
  }
  return { rules, values, tasks, warnings };
}

async function resolveRule({ config, index, files, max_arg_length }) {
  const { rules, values } = configs.get(config);
  try {
    const prepared = await prepare(values[index], files, max_arg_length, rules[index].pass_files);
    const steps = prepared.flatMap((e) => (Array.isArray(e) ? e : [e])).map(actionsOf);
    const has_git_add = steps.some((step) => step.some((a) => a.command?.includes('git add')));
    return { ok: true, steps, has_git_add };
  } catch (err) {
    const reason = err instanceof Error ? err.message : inspect(err);
    return { ok: false, error: `function for '${rules[index].label}' failed: ${reason}` };
  }
}

async function runTask({ config, id, files }) {
  const { tasks } = configs.get(config);
  const output = [];
  const log = (...args) => output.push(format(...args));
  let success = true;
  try {
    await tasks[id].task([...files], { log });
  } catch (err) {
    log('\n%O', err);
    success = false;
  }
  return { ok: true, success, output: output.join('\n').trimEnd() };
}

const operations = { load, resolveRule, runTask };

let running = 0;
let isDone = false;
const rl = createInterface({ input: protoIn, crlfDelay: Infinity });
rl.on('line', async (line) => {
  const request = JSON.parse(line);
  if (request.op === 'end') {
    isDone = true;
    rl.close();
    return;
  }
  // Without the pipe, Node.js ends when a config waits for something that never happens.
  if (running === 0) protoIn.unref();
  running += 1;
  const response = await operations[request.op](request);
  running -= 1;
  if (running === 0) protoIn.ref();
  send({ req_id: request.req_id, ...response });
});
rl.on('close', () => {
  // `staged` was killed.
  if (!isDone) process.exit(1);
  // As with lint-staged, code that still runs can finish, and decides how the process ends.
  protoIn.unref();
});
";

#[derive(Debug, Clone, Deserialize)]
pub struct JsActionSpec {
    pub command: Option<String>,
    pub append_files: Option<bool>,
    pub task_id: Option<usize>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JsRuleSpec {
    /// The name of the rule, or the glob of a lint-staged rule.
    label: String,
    /// Globs of a named rule, or empty for a lint-staged rule.
    files: Vec<String>,
    access: Option<JsAccess>,
    inputs: Vec<String>,
    dynamic: bool,
    steps: Vec<Vec<JsActionSpec>>,
}

/// Which command of a named rule was chosen.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum JsAccess {
    Fix,
    Check,
}

impl JsRuleSpec {
    pub fn patterns(&self) -> FilePatterns {
        if self.files.is_empty() {
            FilePatterns::glob(&self.label)
        } else {
            FilePatterns::list(&self.files)
        }
    }
}

#[derive(Serialize)]
struct LoadRequest<'a> {
    req_id: u64,
    op: &'static str,
    path: &'a Path,
}

#[derive(Deserialize)]
struct LoadResponse {
    ok: bool,
    #[serde(default)]
    unreadable: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    rules: Vec<JsRuleSpec>,
    #[serde(default)]
    warnings: Vec<String>,
    #[serde(default)]
    needs_worker: bool,
}

#[derive(Serialize)]
struct ResolveRuleRequest<'a> {
    req_id: u64,
    op: &'static str,
    config: u64,
    index: usize,
    files: &'a [String],
    max_arg_length: usize,
}

#[derive(Deserialize)]
struct ResolveRuleResponse {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    steps: Vec<Vec<JsActionSpec>>,
    #[serde(default)]
    has_git_add: bool,
}

#[derive(Serialize)]
struct RunTaskRequest<'a> {
    req_id: u64,
    op: &'static str,
    config: u64,
    id: usize,
    files: &'a [String],
}

#[derive(Deserialize)]
struct RunTaskResponse {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    success: bool,
    #[serde(default)]
    output: String,
}

#[derive(Deserialize)]
struct ResponseEnvelope {
    req_id: u64,
}

struct PendingState {
    responses: HashMap<u64, Vec<u8>>,
    closed: bool,
}

/// What code of configs prints. It explains why Node.js ended, or appears afterwards.
struct Printed {
    text: Vec<u8>,
    /// Whether to keep it, or to print it right away.
    is_kept: bool,
}

/// A Node.js process that loads configs and calls their functions.
struct Node {
    /// `None` when it was killed.
    tree: Mutex<Option<ProcessTree>>,
    /// `None` when it has nothing left to do.
    stdin: Mutex<Option<ChildStdin>>,
    pending: Arc<(Mutex<PendingState>, Condvar)>,
    next_req_id: AtomicU64,
    printed: Arc<Mutex<Printed>>,
    stderr: Mutex<Option<JoinHandle<()>>>,
    cancel: CancelToken,
    quiet: bool,
}

impl Node {
    /// Starts Node.js, which `config` needs. When `require_ts` is set, TypeScript stripping must
    /// be available; when only `hint_ts` is set, enable `--experimental-strip-types` proactively if
    /// supported without failing JS-only batches on Node < 22.6.
    fn start(
        config: &Path,
        require_ts: bool,
        hint_ts: bool,
        options: &LoadOptions,
    ) -> Result<(Arc<Self>, bool), ConfigError> {
        let mut command = Command::new("node");
        let mut ts_enabled = false;
        if require_ts || hint_ts {
            let version =
                probe_node_version(&options.cancel).map_err(|message| ConfigError::Parse {
                    path: config.to_path_buf(),
                    message,
                })?;
            if let Some(version) = version {
                match ts_node_mode(version) {
                    TsNodeMode::Native => {
                        ts_enabled = true;
                    }
                    TsNodeMode::ExperimentalFlag => {
                        command.arg("--experimental-strip-types");
                        ts_enabled = true;
                    }
                    TsNodeMode::Unsupported => {
                        if require_ts {
                            return Err(ConfigError::Parse {
                                path: config.to_path_buf(),
                                message: format!(
                                    "loading a dynamic TypeScript config requires Node.js >= 22.6 \
                                     (found v{}.{}); upgrade Node.js or use a data-only config",
                                    version.0, version.1
                                ),
                            });
                        }
                    }
                }
            }
        }
        command
            .args(["--input-type=module", "-e", JS_BRIDGE_SCRIPT, "--"])
            .arg(if options.check { "check" } else { "fix" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut tree = ProcessTree::spawn(&mut command).map_err(|error| {
            let path = config.to_path_buf();
            let message = if error.kind() == ErrorKind::NotFound {
                "JS/TS config files require `node` on PATH".to_owned()
            } else {
                format!("cannot start Node.js: {error}")
            };
            ConfigError::Parse { path, message }
        })?;

        let mut stdout = BufReader::new(tree.child().stdout.take().expect("piped stdout"));
        let pending = Arc::new((
            Mutex::new(PendingState {
                responses: HashMap::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let pending_reader = Arc::clone(&pending);
        thread::spawn(move || {
            let (state, changed) = &*pending_reader;
            let mut line = Vec::new();
            while stdout
                .read_until(b'\n', &mut line)
                .is_ok_and(|read| read > 0)
            {
                if let Ok(response) = serde_json::from_slice::<ResponseEnvelope>(&line) {
                    let mut state = lock(state);
                    state
                        .responses
                        .insert(response.req_id, std::mem::take(&mut line));
                    changed.notify_all();
                }
                line.clear();
            }
            lock(state).closed = true;
            changed.notify_all();
        });

        // Drain `stderr` all the time, so that Node.js never waits for a full pipe.
        let mut stderr = tree.child().stderr.take().expect("piped stderr");
        let printed = Arc::new(Mutex::new(Printed {
            text: Vec::new(),
            is_kept: true,
        }));
        let printed_by_node = Arc::clone(&printed);
        let stderr = thread::spawn(move || {
            const KEPT: usize = 64 * 1024;
            let mut buffer = [0u8; 4096];
            while let Ok(read @ 1..) = stderr.read(&mut buffer) {
                let mut printed = lock(&printed_by_node);
                if printed.is_kept {
                    let rest = KEPT.saturating_sub(printed.text.len()).min(read);
                    printed.text.extend_from_slice(&buffer[..rest]);
                } else {
                    let _ = std::io::stderr().lock().write_all(&buffer[..read]);
                }
            }
        });

        Ok((
            Arc::new(Self {
                stdin: Mutex::new(tree.child().stdin.take()),
                tree: Mutex::new(Some(tree)),
                pending,
                next_req_id: AtomicU64::new(1),
                printed,
                stderr: Mutex::new(Some(stderr)),
                cancel: options.cancel.clone(),
                quiet: options.quiet,
            }),
            ts_enabled,
        ))
    }

    /// Loads configs, all at the same time.
    fn load(self: &Arc<Self>, paths: &[&Path]) -> Vec<Result<LoadedJsConfig, ConfigError>> {
        let sent: Vec<(PathBuf, Result<u64, String>)> = paths
            .iter()
            .map(|path| {
                let target = canonicalize_clean(path);
                let id = self.send(|req_id| LoadRequest {
                    req_id,
                    op: "load",
                    path: &target,
                });
                // An error names the file that the user knows.
                (path.to_path_buf(), id)
            })
            .collect();
        let responses: Vec<_> = sent
            .into_iter()
            .map(|(path, id)| {
                let response = id.and_then(|id| Ok((id, self.receive::<LoadResponse>(id)?)));
                (path, response)
            })
            .collect();
        if !self.quiet {
            let mut printed = lock(&self.printed);
            printed.is_kept = false;
            let text = std::mem::take(&mut printed.text);
            let _ = std::io::stderr().lock().write_all(&text);
        }
        responses
            .into_iter()
            .map(|(path, response)| match response {
                Ok((id, loaded)) if loaded.ok => Ok(LoadedJsConfig {
                    id,
                    rules: loaded.rules,
                    warnings: loaded.warnings,
                    needs_node: loaded.needs_worker,
                    node: Arc::clone(self),
                    warned_git_add: AtomicBool::new(false),
                }),
                Ok((_, failed)) if failed.unreadable => Err(ConfigError::Unreadable {
                    path,
                    message: failed.error,
                }),
                Ok((_, failed)) => Err(ConfigError::Parse {
                    path,
                    message: failed.error,
                }),
                Err(message) => Err(ConfigError::Parse { path, message }),
            })
            .collect()
    }

    /// Tells Node.js that there are no more requests. It ends when no code runs any more.
    fn end(&self) {
        if let Some(mut stdin) = lock(&self.stdin).take() {
            let _ = stdin.write_all(b"{\"op\":\"end\"}\n");
        }
    }

    /// Waits until no code of a config runs any more, and says how it ended. An error that nobody
    /// catches ends Node.js, for example in a promise that nothing waits for. Programs that a config
    /// left running end too, before the run touches any file.
    fn finish(&self) -> Result<(), String> {
        self.end();
        let started = Instant::now();
        let mut has_told = false;
        let status = loop {
            let status = match &mut *lock(&self.tree) {
                Some(tree) => tree.try_wait().map_err(|err| err.to_string())?,
                None => return Err("Node.js was stopped".to_owned()),
            };
            if let Some(status) = status {
                break status;
            }
            if self.cancel.is_cancelled() {
                self.kill();
                return Err("cancelled".to_owned());
            }
            if !has_told && started.elapsed() > Duration::from_secs(2) {
                say!("Waiting for code of a JavaScript config that still runs...");
                has_told = true;
            }
            thread::sleep(
                (started.elapsed() / 10)
                    .clamp(Duration::from_micros(100), Duration::from_millis(10)),
            );
        };
        let reason = self.last_words();
        if status.success() {
            Ok(())
        } else {
            let message = format!("code of a JavaScript config failed after it loaded. {reason}");
            Err(message.trim().to_owned())
        }
    }

    /// What Node.js printed and nobody saw.
    fn last_words(&self) -> String {
        if let Some(stderr) = lock(&self.stderr).take() {
            // A program that a config left running can keep the pipe open.
            let deadline = Instant::now() + Duration::from_millis(200);
            while !stderr.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
        }
        let text = std::mem::take(&mut lock(&self.printed).text);
        String::from_utf8_lossy(&text).trim().to_owned()
    }

    /// Ends Node.js and everything that it started.
    fn kill(&self) {
        if let Some(mut tree) = lock(&self.tree).take() {
            let _ = tree.kill();
        }
    }

    fn has_ended(&self) -> bool {
        match &mut *lock(&self.tree) {
            Some(tree) => !matches!(tree.try_wait(), Ok(None)),
            None => true,
        }
    }

    /// Sends a request, and returns the ID of its response.
    fn send<Request: Serialize>(&self, request: impl Fn(u64) -> Request) -> Result<u64, String> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let mut line = serde_json::to_string(&request(req_id)).map_err(|err| err.to_string())?;
        line.push('\n');
        // When Node.js ended, `receive` knows more about it.
        if let Some(stdin) = &mut *lock(&self.stdin) {
            let _ = stdin
                .write_all(line.as_bytes())
                .and_then(|()| stdin.flush());
        }
        Ok(req_id)
    }

    fn receive<Response: DeserializeOwned>(&self, req_id: u64) -> Result<Response, String> {
        const TICK: Duration = Duration::from_millis(20);
        let (state, changed) = &*self.pending;
        let mut ticks_after_end = 0;
        let mut guard = lock(state);
        loop {
            if let Some(response) = guard.responses.remove(&req_id) {
                return serde_json::from_slice(&response)
                    .map_err(|err| format!("invalid response from Node.js: {err}"));
            }
            if self.cancel.is_cancelled() {
                drop(guard);
                self.kill();
                return Err("cancelled".to_owned());
            }
            // The last response can still be on the way, and a program that a config left running
            // can keep the pipe open.
            if guard.closed || ticks_after_end > 2 {
                drop(guard);
                self.kill();
                let message = format!("Node.js ended early. {}", self.last_words());
                return Err(message.trim().to_owned());
            }
            guard = changed
                .wait_timeout(guard, TICK)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            if self.has_ended() {
                ticks_after_end += 1;
            }
        }
    }

    fn request<Request: Serialize, Response: DeserializeOwned>(
        &self,
        request: impl Fn(u64) -> Request,
    ) -> Result<Response, String> {
        self.receive(self.send(request)?)
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.kill();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct StartedNode {
    node: Arc<Node>,
    ts_enabled: bool,
}

/// Runs the JavaScript configs of a run. Like lint-staged, this uses one process, whose working
/// directory is the one of `staged`.
pub struct Programs {
    options: LoadOptions,
    node: OnceLock<StartedNode>,
    ts_node: OnceLock<Arc<Node>>,
}

impl Programs {
    pub fn new(options: LoadOptions) -> Self {
        Self {
            options,
            node: OnceLock::new(),
            ts_node: OnceLock::new(),
        }
    }

    /// Loads configs, all at the same time. They are programs that can change files, so this has to
    /// happen after the backup.
    pub fn load(
        &self,
        paths: &[&Path],
        ctx: &ResolveContext<'_>,
    ) -> Result<Vec<Result<LoadedConfig, ConfigError>>, ConfigError> {
        self.load_with_ts_hint(paths, false, ctx)
    }

    /// Like [`Self::load`], with `ts_hint` signaling that later batches in the same run may load
    /// TypeScript configs so the shared Node process starts with type stripping enabled when
    /// supported.
    pub fn load_with_ts_hint(
        &self,
        paths: &[&Path],
        ts_hint: bool,
        ctx: &ResolveContext<'_>,
    ) -> Result<Vec<Result<LoadedConfig, ConfigError>>, ConfigError> {
        let Some(first) = paths.first() else {
            return Ok(Vec::new());
        };
        if let Some(hidden) = paths.iter().find(|path| !path.is_file()) {
            return Err(ConfigError::Hidden(hidden.to_path_buf()));
        }
        let ts_config = paths.iter().copied().find(|path| is_ts_config_path(path));
        let node: &Arc<Node> = if let Some(started) = self.node.get() {
            if let Some(ts_path) = ts_config
                && !started.ts_enabled
            {
                if let Some(ts_node) = self.ts_node.get() {
                    ts_node
                } else {
                    let (ts_node, _) = Node::start(ts_path, true, true, &self.options)?;
                    self.ts_node.get_or_init(|| ts_node)
                }
            } else {
                &started.node
            }
        } else {
            let start_for = ts_config.unwrap_or(first);
            let (node, ts_enabled) =
                Node::start(start_for, ts_config.is_some(), ts_hint, &self.options)?;
            &self
                .node
                .get_or_init(|| StartedNode { node, ts_enabled })
                .node
        };
        let loaded = node.load(paths).into_iter().map(|config| match config {
            Ok(config) => Ok(LoadedConfig::from(config)),
            // lint-staged loads configs before it hides anything.
            Err(ConfigError::Unreadable { path, message }) if ctx.hides_untracked => {
                Err(ConfigError::Parse {
                    path,
                    message: format!(
                        "{message}\n`--hide-all` hides files that Git does not track. If the config \
                         needs one of them, run `git add` on it first"
                    ),
                })
            }
            Err(error) => Err(error),
        });
        Ok(loaded.collect())
    }

    /// No config has to load any more, and none of them has functions.
    pub fn end(&self) {
        if let Some(started) = self.node.get() {
            started.node.end();
        }
        if let Some(ts_node) = self.ts_node.get() {
            ts_node.end();
        }
    }

    /// See [`CommandResolver::finished`].
    pub fn finished(&self, succeeded: bool) -> Result<(), ResolveError> {
        let mut first_err = None;
        for node in self
            .node
            .get()
            .map(|started| &started.node)
            .into_iter()
            .chain(self.ts_node.get())
        {
            if succeeded {
                if let Err(err) = node.finish()
                    && first_err.is_none()
                {
                    first_err = Some(ResolveError::Custom(err));
                }
            } else {
                node.kill();
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

pub struct LoadedJsConfig {
    /// How Node.js knows this config.
    id: u64,
    pub rules: Vec<JsRuleSpec>,
    pub warnings: Vec<String>,
    /// Whether it has functions, which Node.js calls later.
    pub needs_node: bool,
    node: Arc<Node>,
    warned_git_add: AtomicBool,
}

impl LoadedJsConfig {
    /// The task of a rule for `files`, or `None` when its function returned no commands.
    /// `arguments` are the same files as a function gets them. Commands run in `dir`, or in the
    /// working directory of the run.
    pub fn task(
        &self,
        index: usize,
        files: Vec<String>,
        arguments: &[String],
        dir: Option<&Path>,
        ctx: &ResolveContext<'_>,
    ) -> Result<Option<ResolvedTask>, ResolveError> {
        let steps = self.resolve_rule(index, arguments, dir, ctx.max_arg_length)?;
        if steps.is_empty() {
            return Ok(None);
        }
        let rule = &self.rules[index];
        let mut task = ResolvedTask::new(rule.label.clone(), steps, files);
        match rule.access {
            Some(JsAccess::Fix) => task.access = Access::Writes,
            Some(JsAccess::Check) => task.access = Access::Reads,
            None => {}
        }
        if !rule.inputs.is_empty() {
            let dir = dir.unwrap_or(ctx.cwd);
            task.inputs = Some(Inputs::new(ctx.repo_root, dir, rule.inputs.clone())?);
        }
        Ok(Some(task))
    }

    fn resolve_rule(
        &self,
        index: usize,
        files: &[String],
        dir: Option<&Path>,
        max_arg_length: usize,
    ) -> Result<Vec<Vec<TaskAction>>, ResolveError> {
        let raw_steps = if self.rules[index].dynamic {
            let resp: ResolveRuleResponse = self
                .node
                .request(|req_id| ResolveRuleRequest {
                    req_id,
                    op: "resolveRule",
                    config: self.id,
                    index,
                    files,
                    max_arg_length,
                })
                .map_err(ResolveError::Custom)?;
            if !resp.ok {
                return Err(ResolveError::Custom(
                    resp.error
                        .unwrap_or_else(|| "JS command function failed".to_owned()),
                ));
            }
            if resp.has_git_add
                && !self.node.quiet
                && !self.warned_git_add.swap(true, Ordering::AcqRel)
            {
                say!("{GIT_ADD_WARNING}");
            }
            resp.steps
        } else {
            self.rules[index].steps.clone()
        };

        Ok(raw_steps
            .into_iter()
            .map(|step| {
                step.into_iter()
                    .filter_map(|action| self.to_action(action, dir))
                    .collect::<Vec<_>>()
            })
            .filter(|step| !step.is_empty())
            .collect())
    }

    fn to_action(&self, action: JsActionSpec, dir: Option<&Path>) -> Option<TaskAction> {
        let cwd = dir.map(Path::to_path_buf);
        if let Some(id) = action.task_id {
            return Some(TaskAction::Callback {
                title: action.title.unwrap_or_default(),
                callback: Arc::new(JsTaskCallback {
                    config: self.id,
                    id,
                    node: Arc::clone(&self.node),
                }),
                cwd,
            });
        }
        let mut spec = CommandSpec::parse_command_string(&action.command?)?;
        spec.append_files = action.append_files.unwrap_or(true);
        spec.cwd = cwd;
        Some(TaskAction::Command(spec))
    }
}

struct JsTaskCallback {
    config: u64,
    id: usize,
    node: Arc<Node>,
}

impl TaskCallback for JsTaskCallback {
    fn run(&self, files: &[String]) -> CallbackResult {
        let normalized: Vec<String> = files
            .iter()
            .map(|f| {
                if cfg!(windows) {
                    f.replace('\\', "/")
                } else {
                    f.clone()
                }
            })
            .collect();
        let res: Result<RunTaskResponse, String> = self.node.request(|req_id| RunTaskRequest {
            req_id,
            op: "runTask",
            config: self.config,
            id: self.id,
            files: &normalized,
        });
        match res {
            Ok(resp) if resp.ok => CallbackResult {
                success: resp.success,
                output: resp.output,
            },
            Ok(resp) => CallbackResult {
                success: false,
                output: resp.error.unwrap_or_else(|| "JS task failed".to_owned()),
            },
            Err(err) => CallbackResult {
                success: false,
                output: err,
            },
        }
    }
}

/// Resolver for a JavaScript config that the user names with `--config`.
pub struct ExplicitProgramResolver {
    path: PathBuf,
    relative: bool,
    programs: Programs,
    config: OnceLock<LoadedConfig>,
}

impl ExplicitProgramResolver {
    pub fn new(path: PathBuf, relative: bool, options: LoadOptions) -> Self {
        Self {
            path,
            relative,
            programs: Programs::new(options),
            config: OnceLock::new(),
        }
    }

    fn load(&self, ctx: &ResolveContext<'_>) -> Result<LoadedConfig, ConfigError> {
        let config = self.programs.load(&[&self.path], ctx)?.remove(0)?;
        if !config.needs_node() {
            self.programs.end();
        }
        if !self.programs.options.quiet {
            for warning in &config.warnings {
                say!("{warning}");
            }
        }
        Ok(config)
    }
}

impl CommandResolver for ExplicitProgramResolver {
    fn is_pure(&self) -> bool {
        false
    }

    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let config = if let Some(config) = self.config.get() {
            config
        } else {
            let config = self.load(ctx);
            let config = config.map_err(|error| ResolveError::Custom(error.to_string()))?;
            self.config.get_or_init(|| config)
        };
        let ConfigRules::Js(js) = &config.rules else {
            return Ok(Vec::new());
        };
        let mut tasks = Vec::new();
        for (index, rule) in js.rules.iter().enumerate() {
            let matched = ctx.matching_files(&rule.patterns())?;
            if matched.is_empty() {
                continue;
            }
            let arguments: Vec<String> = matched
                .iter()
                .map(|file| format_js_file_arg(file, self.relative))
                .collect();
            let files = matched.iter().map(|f| f.repo_path.clone()).collect();
            tasks.extend(js.task(index, files, &arguments, None, ctx)?);
        }
        Ok(tasks)
    }

    fn finished(&self, succeeded: bool) -> Result<(), ResolveError> {
        self.programs.finished(succeeded)
    }
}

fn format_js_file_arg(file: &StagedFile, relative: bool) -> String {
    if relative {
        file.cwd_rel_path.clone()
    } else {
        js_path(&file.abs_path)
    }
}

/// lint-staged passes functions paths with forward slashes.
pub fn js_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_node_versions_and_selects_ts_strip_mode() {
        assert_eq!(parse_node_version("v20.19.0\n"), Some((20, 19)));
        assert_eq!(parse_node_version("v22.6.0"), Some((22, 6)));
        assert_eq!(parse_node_version("v22.18.0"), Some((22, 18)));
        assert_eq!(parse_node_version("v23.5.0"), Some((23, 5)));
        assert_eq!(parse_node_version("v23.6.0"), Some((23, 6)));
        assert_eq!(parse_node_version("v24.1.2"), Some((24, 1)));
        assert_eq!(parse_node_version("not-a-version"), None);

        assert_eq!(ts_node_mode((20, 19)), TsNodeMode::Unsupported);
        assert_eq!(ts_node_mode((22, 5)), TsNodeMode::Unsupported);
        assert_eq!(ts_node_mode((22, 6)), TsNodeMode::ExperimentalFlag);
        assert_eq!(ts_node_mode((22, 17)), TsNodeMode::ExperimentalFlag);
        assert_eq!(ts_node_mode((22, 18)), TsNodeMode::Native);
        assert_eq!(ts_node_mode((23, 0)), TsNodeMode::ExperimentalFlag);
        assert_eq!(ts_node_mode((23, 5)), TsNodeMode::ExperimentalFlag);
        assert_eq!(ts_node_mode((23, 6)), TsNodeMode::Native);
        assert_eq!(ts_node_mode((24, 0)), TsNodeMode::Native);
    }

    #[cfg(unix)]
    #[test]
    fn probe_node_version_respects_cancellation_and_timeout() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("staged-node-probe-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-node");
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cancel = CancelToken::new();
        let cancel_bg = cancel.clone();
        let started = Instant::now();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            cancel_bg.cancel();
        });
        let err = probe_node_version_with(script.as_os_str(), Duration::from_secs(10), &cancel)
            .unwrap_err();
        assert!(err.contains("interrupted"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cancelled probe took too long: {:?}",
            started.elapsed()
        );

        let started = Instant::now();
        let err = probe_node_version_with(
            script.as_os_str(),
            Duration::from_millis(80),
            &CancelToken::new(),
        )
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timed-out probe took too long: {:?}",
            started.elapsed()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
