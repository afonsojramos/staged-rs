use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use staged_core::{
    Access, CallbackResult, CancelToken, CommandResolver, CommandSpec, FilePatterns, Inputs,
    ProcessTree, ResolveContext, ResolveError, ResolvedTask, StagedFile, TaskAction, TaskCallback,
};

use crate::config::{
    ConfigError, ConfigRules, GIT_ADD_WARNING, LoadOptions, LoadedConfig, RawCommand,
    RawCommandValue, RawJsConfig, RawJsEntry, RawNamedRule, ValidatedJsAction, ValidatedJsRule,
    validate_raw_js_config,
};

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

function isTaskObject(v) {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

// Materialize dense elements without turning sparse array holes into `undefined` or JSON `null`.
function dense(arr) {
  const out = [];
  for (let i = 0; i < arr.length; i += 1) {
    if (i in arr) out.push(arr[i]);
  }
  return out;
}

function isSequentialTasks(commands, depth = 0, allowFunctions = true) {
  if (Array.isArray(commands)) {
    return depth < 2 && dense(commands).every((c) => isSequentialTasks(c, depth + 1, allowFunctions));
  }
  return typeof commands === 'string' || (allowFunctions && typeof commands === 'function');
}

function containsFunction(v) {
  return Array.isArray(v) ? dense(v).some(containsFunction) : typeof v === 'function';
}

function actionsOf(entry) {
  return Array.isArray(entry) ? dense(entry).flatMap(actionsOf) : [entry];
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
      dense(commands).map((c) => prepare(c, files, maxArgLength, passFiles, depth + 1))
    );
    return [children.flat()];
  }
  const toAction = (cmd) =>
    Array.isArray(cmd) ? dense(cmd).map(toAction) : { command: String(cmd), append_files: !isFn && passFiles };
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

function extractStrings(value) {
  // `Array.from` turns holes into `undefined`, which `every` would skip.
  const list = Array.isArray(value) ? Array.from(value) : [value];
  return list.every((entry) => typeof entry === 'string') ? list : null;
}

function extractCommandValue(value, values, tasks) {
  if (value === undefined || value === null) {
    return { kind: 'null_or_undefined' };
  }
  if (isTaskObject(value)) {
    if (typeof value.title === 'string' && typeof value.task === 'function') {
      const id = tasks.length;
      tasks.push(value);
      return { kind: 'task', task_id: id, title: value.title };
    }
    return { kind: 'invalid_object' };
  }
  if (!isSequentialTasks(value)) {
    return { kind: 'invalid' };
  }
  if (containsFunction(value)) {
    const id = values.length;
    values.push(value);
    return { kind: 'function', value_id: id };
  }
  const list = Array.isArray(value) ? dense(value) : [value];
  const steps = list.map((commands) =>
    (Array.isArray(commands) ? dense(commands) : [commands]).map((cmd) => String(cmd))
  );
  return { kind: 'commands', steps };
}

// Extract raw runtime structure; Rust validates options, fixes braces, selects fix/check, and emits warnings.
function extractConfig(raw) {
  if (typeof raw !== 'object' && typeof raw !== 'function') {
    fail('configuration should be an object or a function');
  }
  const rawEntries = typeof raw === 'function' ? [['*', raw]] : Object.entries(raw);
  const root_lists_files =
    typeof raw === 'object' && (typeof raw.files === 'string' || Array.isArray(raw.files));
  const root_has_rule_option =
    typeof raw === 'object' && ['fix', 'check', 'task'].some((option) => option in raw);
  const values = [];
  const tasks = [];
  const entries = [];

  for (const [key, entry] of rawEntries) {
    if (key === '$schema') {
      entries.push({ key, kind: 'ignored' });
      continue;
    }
    if (isTaskObject(entry) && 'files' in entry) {
      entries.push({
        key,
        kind: 'named',
        keys: Object.keys(entry),
        has_task: 'task' in entry,
        files: extractStrings(entry.files),
        inputs: entry.inputs == null ? [] : extractStrings(entry.inputs),
        pass_files:
          entry.passFiles === undefined
            ? true
            : typeof entry.passFiles === 'boolean'
              ? entry.passFiles
              : null,
        fix: extractCommandValue(entry.fix, values, tasks),
        check: extractCommandValue(entry.check, values, tasks),
      });
    } else {
      entries.push({
        key,
        kind: 'value',
        value: extractCommandValue(entry, values, tasks),
      });
    }
  }
  return { root_lists_files, root_has_rule_option, entries, values, tasks };
}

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
    const { root_lists_files, root_has_rule_option, entries, values, tasks } = extractConfig(raw);
    configs.set(req_id, { values, tasks });
    return { ok: true, root_lists_files, root_has_rule_option, entries };
  } catch (err) {
    return { ok: false, unreadable, error: messageOf(err) };
  }
}

async function resolveRule({ config, value_id, label, pass_files, files, max_arg_length }) {
  const { values } = configs.get(config);
  try {
    const prepared = await prepare(values[value_id], files, max_arg_length, pass_files);
    const steps = prepared.flatMap((e) => (Array.isArray(e) ? e : [e])).map(actionsOf);
    return { ok: true, steps };
  } catch (err) {
    const reason = err instanceof Error ? err.message : inspect(err);
    return { ok: false, error: `function for '${label}' failed: ${reason}` };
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

#[derive(Debug, Clone)]
pub struct JsRuleSpec {
    /// The name of the rule, or the glob of a lint-staged rule.
    label: String,
    /// Globs of a named rule, or empty for a lint-staged rule.
    files: Vec<String>,
    access: Option<Access>,
    inputs: Vec<String>,
    pass_files: bool,
    dynamic_value_id: Option<usize>,
    steps: Vec<Vec<JsActionSpec>>,
}

impl From<ValidatedJsRule> for JsRuleSpec {
    fn from(rule: ValidatedJsRule) -> Self {
        let steps = rule
            .steps
            .into_iter()
            .map(|step| {
                step.into_iter()
                    .map(|action| match action {
                        ValidatedJsAction::Command { text, append_files } => JsActionSpec {
                            command: Some(text),
                            append_files: Some(append_files),
                            task_id: None,
                            title: None,
                        },
                        ValidatedJsAction::Task { task_id, title } => JsActionSpec {
                            command: None,
                            append_files: None,
                            task_id: Some(task_id),
                            title: Some(title),
                        },
                    })
                    .collect()
            })
            .collect();
        Self {
            label: rule.label,
            files: rule.files,
            access: rule.access,
            inputs: rule.inputs,
            pass_files: rule.pass_files,
            dynamic_value_id: rule.dynamic_value_id,
            steps,
        }
    }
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

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireCommandValue {
    NullOrUndefined,
    Invalid,
    InvalidObject,
    Commands { steps: Vec<Vec<String>> },
    Function { value_id: usize },
    Task { task_id: usize, title: String },
}

impl From<WireCommandValue> for RawCommandValue {
    fn from(wire: WireCommandValue) -> Self {
        match wire {
            WireCommandValue::NullOrUndefined => Self::NullOrUndefined,
            WireCommandValue::Invalid => Self::Invalid,
            WireCommandValue::InvalidObject => Self::InvalidObject,
            WireCommandValue::Commands { steps } => Self::Commands(
                steps
                    .into_iter()
                    .map(|step| {
                        step.into_iter()
                            .map(|text| RawCommand {
                                text,
                                append_files: true,
                            })
                            .collect()
                    })
                    .collect(),
            ),
            WireCommandValue::Function { value_id } => Self::Function { value_id },
            WireCommandValue::Task { task_id, title } => Self::Task { task_id, title },
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireEntry {
    Ignored {
        key: String,
    },
    Named {
        key: String,
        keys: Vec<String>,
        has_task: bool,
        files: Option<Vec<String>>,
        inputs: Option<Vec<String>>,
        pass_files: Option<bool>,
        fix: WireCommandValue,
        check: WireCommandValue,
    },
    Value {
        key: String,
        value: WireCommandValue,
    },
}

impl From<WireEntry> for (String, RawJsEntry) {
    fn from(wire: WireEntry) -> Self {
        match wire {
            WireEntry::Ignored { key } => (key, RawJsEntry::Ignored),
            WireEntry::Named {
                key,
                keys,
                has_task,
                files,
                inputs,
                pass_files,
                fix,
                check,
            } => (
                key,
                RawJsEntry::Named(RawNamedRule {
                    keys,
                    has_task,
                    files,
                    inputs,
                    pass_files,
                    fix: fix.into(),
                    check: check.into(),
                }),
            ),
            WireEntry::Value { key, value } => (key, RawJsEntry::Value(value.into())),
        }
    }
}

#[derive(Serialize)]
struct LoadRequest<'a> {
    req_id: u64,
    op: &'static str,
    path: &'a Path,
}

#[derive(Default, Deserialize)]
struct WireRootFlags {
    #[serde(default)]
    root_lists_files: bool,
    #[serde(default)]
    root_has_rule_option: bool,
}

#[derive(Deserialize)]
struct LoadResponse {
    ok: bool,
    #[serde(default)]
    unreadable: bool,
    #[serde(default)]
    error: String,
    #[serde(flatten)]
    root: WireRootFlags,
    #[serde(default)]
    entries: Vec<WireEntry>,
}

#[derive(Serialize)]
struct ResolveRuleRequest<'a> {
    req_id: u64,
    op: &'static str,
    config: u64,
    value_id: usize,
    label: &'a str,
    pass_files: bool,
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

enum WriterMsg {
    Line(Vec<u8>),
    End,
}

/// A Node.js process that loads configs and calls their functions.
struct Node {
    /// `None` when it was killed.
    tree: Mutex<Option<ProcessTree>>,
    /// Non-blocking channel feeding a dedicated stdin writer thread so large requests never block
    /// cancellation when Node's event loop stalls. `None` once closed or killed.
    stdin: Mutex<Option<mpsc::Sender<WriterMsg>>>,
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
            .args(["--input-type=module", "-e", JS_BRIDGE_SCRIPT])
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

        let mut stdin = tree.child().stdin.take().expect("piped stdin");
        let (stdin_tx, stdin_rx) = mpsc::channel::<WriterMsg>();
        thread::spawn(move || {
            for msg in stdin_rx {
                match msg {
                    WriterMsg::Line(bytes) => {
                        if stdin
                            .write_all(&bytes)
                            .and_then(|()| stdin.flush())
                            .is_err()
                        {
                            break;
                        }
                    }
                    WriterMsg::End => {
                        let _ = stdin
                            .write_all(b"{\"op\":\"end\"}\n")
                            .and_then(|()| stdin.flush());
                        break;
                    }
                }
            }
        });

        Ok((
            Arc::new(Self {
                stdin: Mutex::new(Some(stdin_tx)),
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
    fn load(
        self: &Arc<Self>,
        paths: &[&Path],
        options: &LoadOptions,
        cancel: &CancelToken,
    ) -> Vec<Result<LoadedJsConfig, ConfigError>> {
        let sent: Vec<(PathBuf, Result<u64, String>)> = paths
            .iter()
            .map(|path| {
                let target = canonicalize_clean(path);
                let id = self.send_cancellable(Some(cancel), |req_id| LoadRequest {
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
                let response = id.and_then(|id| {
                    Ok((
                        id,
                        self.receive_with_cancel::<LoadResponse>(id, Some(cancel))?,
                    ))
                });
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
                Ok((id, loaded)) if loaded.ok => {
                    let raw = RawJsConfig {
                        root_lists_files: loaded.root.root_lists_files,
                        root_has_rule_option: loaded.root.root_has_rule_option,
                        entries: loaded.entries.into_iter().map(Into::into).collect(),
                    };
                    let validated = validate_raw_js_config(&path, raw, options)?;
                    Ok(LoadedJsConfig {
                        id,
                        rules: validated.rules.into_iter().map(Into::into).collect(),
                        warnings: validated.warnings,
                        needs_node: validated.needs_node,
                        node: Arc::clone(self),
                        warned_git_add: AtomicBool::new(false),
                    })
                }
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
        if let Some(stdin) = lock(&self.stdin).take() {
            let _ = stdin.send(WriterMsg::End);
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
        let _ = lock(&self.stdin).take();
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

    /// Queues a request onto the non-blocking stdin writer thread and returns its response ID.
    fn send_cancellable<Request: Serialize>(
        &self,
        extra_cancel: Option<&CancelToken>,
        request: impl Fn(u64) -> Request,
    ) -> Result<u64, String> {
        if self.cancel.is_cancelled() || extra_cancel.is_some_and(CancelToken::is_cancelled) {
            self.kill();
            return Err("cancelled".to_owned());
        }
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let mut line = serde_json::to_string(&request(req_id)).map_err(|err| err.to_string())?;
        line.push('\n');
        // When Node.js ended, `receive_with_cancel` knows more about it.
        if let Some(stdin) = &*lock(&self.stdin) {
            let _ = stdin.send(WriterMsg::Line(line.into_bytes()));
        }
        Ok(req_id)
    }

    fn receive_with_cancel<Response: DeserializeOwned>(
        &self,
        req_id: u64,
        extra_cancel: Option<&CancelToken>,
    ) -> Result<Response, String> {
        const TICK: Duration = Duration::from_millis(20);
        let (state, changed) = &*self.pending;
        let mut ticks_after_end = 0;
        let mut guard = lock(state);
        loop {
            if let Some(response) = guard.responses.remove(&req_id) {
                return serde_json::from_slice(&response)
                    .map_err(|err| format!("invalid response from Node.js: {err}"));
            }
            if self.cancel.is_cancelled() || extra_cancel.is_some_and(CancelToken::is_cancelled) {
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

    fn request_cancellable<Request: Serialize, Response: DeserializeOwned>(
        &self,
        cancel: &CancelToken,
        request: impl Fn(u64) -> Request,
    ) -> Result<Response, String> {
        let req_id = self.send_cancellable(Some(cancel), request)?;
        self.receive_with_cancel(req_id, Some(cancel))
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
        let loaded = node.load(paths, &self.options, ctx.cancel).into_iter().map(|config| match config {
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
        let steps = self.resolve_rule(index, arguments, dir, ctx.max_arg_length, ctx.cancel)?;
        if steps.is_empty() {
            return Ok(None);
        }
        let rule = &self.rules[index];
        let mut task = ResolvedTask::new(rule.label.clone(), steps, files);
        if let Some(access) = rule.access {
            task.access = access;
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
        cancel: &CancelToken,
    ) -> Result<Vec<Vec<TaskAction>>, ResolveError> {
        let rule = &self.rules[index];
        let raw_steps = if let Some(value_id) = rule.dynamic_value_id {
            let resp: ResolveRuleResponse = self
                .node
                .request_cancellable(cancel, |req_id| ResolveRuleRequest {
                    req_id,
                    op: "resolveRule",
                    config: self.id,
                    value_id,
                    label: &rule.label,
                    pass_files: rule.pass_files,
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
            let has_git_add = resp.steps.iter().flatten().any(|action| {
                action
                    .command
                    .as_deref()
                    .is_some_and(|command| command.contains("git add"))
            });
            if has_git_add && !self.node.quiet && !self.warned_git_add.swap(true, Ordering::AcqRel)
            {
                say!("{GIT_ADD_WARNING}");
            }
            resp.steps
        } else {
            rule.steps.clone()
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
    fn run(&self, files: &[String], cancel: &CancelToken) -> CallbackResult {
        if cancel.is_cancelled() {
            return CallbackResult {
                success: false,
                output: "cancelled".to_owned(),
            };
        }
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
        let res: Result<RunTaskResponse, String> =
            self.node
                .request_cancellable(cancel, |req_id| RunTaskRequest {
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

    #[test]
    fn cancelling_a_large_request_to_a_stalled_node_worker_returns_promptly() {
        if Command::new("node").arg("--version").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "staged-node-stalled-write-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("staged.config.mjs");
        // Rule 1 responds immediately then blocks the Node event loop synchronously on the next
        // turn so stdin fills up when Rule 2 sends >256 KiB of paths.
        std::fs::write(
            &cfg,
            r"
export default {
  'a.ts': () => {
    setTimeout(() => {
      const end = Date.now() + 15000;
      while (Date.now() < end) {}
    }, 0);
    return 'echo first';
  },
  'b.ts': (files) => 'echo ' + files.length,
};
",
        )
        .unwrap();

        let cancel = CancelToken::new();
        let options = LoadOptions {
            cancel: cancel.clone(),
            quiet: true,
            check: false,
            package_types: crate::js_text::PackageTypeCache::default(),
        };
        let (node, _) = Node::start(&cfg, false, false, &options).expect("start node");
        let loaded = node
            .load(&[cfg.as_path()], &options, &cancel)
            .remove(0)
            .expect("load config");

        // Trigger the event-loop stall after Rule 1 responds.
        let _ = loaded
            .resolve_rule(0, &["a.ts".to_owned()], None, 128 * 1024, &cancel)
            .expect("first rule resolves");
        thread::sleep(Duration::from_millis(50));

        // Build a payload well above OS pipe capacity (>256 KiB).
        let huge_files: Vec<String> = (0..12_000)
            .map(|i| format!("packages/deeply/nested/path/file_{i:05}.ts"))
            .collect();
        let trigger = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            trigger.cancel();
        });

        let started = Instant::now();
        let err = loaded
            .resolve_rule(1, &huge_files, None, 128 * 1024, &cancel)
            .expect_err("large request to stalled worker must cancel");
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cancellation blocked on full stdin pipe: {:?}",
            started.elapsed()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
