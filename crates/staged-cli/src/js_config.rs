use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use staged_core::{
    Access, CallbackResult, CancelToken, CommandResolver, CommandSpec, FilePatterns, Inputs,
    ResolveContext, ResolveError, ResolvedTask, StagedFile, TaskAction, TaskCallback,
};

use crate::config::{ConfigError, GIT_ADD_WARNING, LoadOptions};

/// File extensions evaluated via the on-demand Node.js bridge.
pub fn is_js_config_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "js" | "mjs" | "cjs" | "ts" | "mts" | "cts"
        )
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

/// Embedded Node.js helper for loading `.lintstagedrc.{js,mjs,cjs,ts,mts,cts}`,
/// `lint-staged.config.*`, and `staged.config.*` files. Never spawned for JSON/YAML/TOML configs.
const JS_BRIDGE_SCRIPT: &str = r"
import { pathToFileURL } from 'node:url';
import { createInterface } from 'node:readline';
import { format, inspect } from 'node:util';

// Isolate the JSON-RPC protocol channel from user code (`console.log`, `process.stdout.write`).
const protoWrite = process.stdout.write.bind(process.stdout);
process.stdout.write = process.stderr.write.bind(process.stderr);

function send(msg) {
  protoWrite(JSON.stringify(msg) + '\n');
}

const configPath = process.argv[1];
const preferCheck = process.argv[2] === 'check';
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

let raw;
try {
  const mod = await import(pathToFileURL(configPath).href);
  let exported = Object.prototype.hasOwnProperty.call(mod, 'default') ? mod.default : mod;
  if (
    exported &&
    typeof exported === 'object' &&
    exported.__esModule &&
    Object.prototype.hasOwnProperty.call(exported, 'default')
  ) {
    exported = exported.default;
  }
  raw = await exported;
} catch (err) {
  send({ ok: false, error: err instanceof Error ? err.message : String(err) });
  process.exit(0);
}

if (!raw || (typeof raw !== 'object' && typeof raw !== 'function')) {
  send({ ok: false, error: 'configuration should be an object or a function' });
  process.exit(0);
}

const entries = typeof raw === 'function' ? [['*', raw]] : Object.entries(raw);
if (entries.length === 0) {
  send({ ok: false, empty: true, error: 'configuration is empty' });
  process.exit(0);
}

const listsFiles = typeof raw.files === 'string' || Array.isArray(raw.files);
if (listsFiles && ['fix', 'check', 'task'].some((option) => option in raw)) {
  send({ ok: false, error: 'a rule with `files` needs a name, for example `lint: { files, fix }`' });
  process.exit(0);
}

const rules = [];
const values = [];
const tasks = [];
const warnings = [];
let usesGitAdd = false;

function fail(error) {
  send({ ok: false, error });
  process.exit(0);
}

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
  return value === undefined || value === null || isBlank(value);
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
  send({ ok: false, empty: true, error: 'configuration is empty' });
  process.exit(0);
}

if (usesGitAdd) {
  warnings.push('⚠ Some of your tasks use `git add` command. Please remove it from the config since all modifications made by tasks will be automatically added to the git commit index.');
}

const needsWorker = rules.some((r) => r.dynamic) || tasks.length > 0;
send({ ok: true, rules, warnings, needs_worker: needsWorker });

if (!needsWorker) {
  process.exit(0);
}

async function handleRequest(req) {
  const req_id = req.req_id;
  if (req.op === 'resolveRule') {
    try {
      const prepared = await prepare(values[req.index], req.files, req.max_arg_length, rules[req.index].pass_files);
      const steps = prepared.flatMap((e) => (Array.isArray(e) ? e : [e])).map(actionsOf);
      const hasGitAdd = steps.some((step) => step.some((a) => a.command?.includes('git add')));
      send({ req_id, ok: true, steps, has_git_add: hasGitAdd });
    } catch (err) {
      send({
        req_id,
        ok: false,
        error: `function for '${rules[req.index].label}' failed: ${err instanceof Error ? err.message : inspect(err)}`,
      });
    }
  } else if (req.op === 'runTask') {
    const output = [];
    const log = (...args) => output.push(format(...args));
    try {
      await tasks[req.id].task([...req.files], { log });
      send({ req_id, ok: true, success: true, output: output.join('\n').trimEnd() });
    } catch (err) {
      log('\n%O', err);
      send({ req_id, ok: true, success: false, output: output.join('\n').trimEnd() });
    }
  }
}

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
rl.on('line', (line) => {
  if (!line.trim()) return;
  let req;
  try {
    req = JSON.parse(line);
  } catch (err) {
    send({ req_id: 0, ok: false, error: String(err) });
    return;
  }
  void handleRequest(req);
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

#[derive(Deserialize)]
struct InitResponse {
    ok: bool,
    #[serde(default)]
    empty: bool,
    #[serde(default)]
    error: Option<String>,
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
    responses: HashMap<u64, String>,
    closed: bool,
}

struct NodeWorker {
    child: Mutex<Option<Child>>,
    stdin: Mutex<ChildStdin>,
    pending: Arc<(Mutex<PendingState>, Condvar)>,
    next_req_id: AtomicU64,
    cancel: CancelToken,
}

impl NodeWorker {
    fn kill_child(&self) {
        if let Some(mut child) = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn request<Req: Serialize, Res: for<'de> Deserialize<'de>>(
        &self,
        req_id: u64,
        req: &Req,
    ) -> Result<Res, String> {
        if self.cancel.is_cancelled() {
            self.kill_child();
            return Err("cancelled".to_owned());
        }

        let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
        line.push('\n');
        {
            let mut stdin = self.stdin.lock().unwrap_or_else(PoisonError::into_inner);
            stdin
                .write_all(line.as_bytes())
                .and_then(|()| stdin.flush())
                .map_err(|e| format!("failed to talk to Node.js config worker: {e}"))?;
        }

        let (lock, cv) = &*self.pending;
        let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(raw) = guard.responses.remove(&req_id) {
                return serde_json::from_str(&raw)
                    .map_err(|e| format!("invalid response from Node.js config worker: {e}"));
            }
            if self.cancel.is_cancelled() {
                drop(guard);
                self.kill_child();
                return Err("cancelled".to_owned());
            }
            if guard.closed {
                return Err("Node.js config worker exited unexpectedly".to_owned());
            }
            let (next_guard, _) = cv
                .wait_timeout(guard, Duration::from_millis(20))
                .unwrap_or_else(PoisonError::into_inner);
            guard = next_guard;
        }
    }
}

impl Drop for NodeWorker {
    fn drop(&mut self) {
        self.kill_child();
    }
}

pub struct LoadedJsConfig {
    pub path: PathBuf,
    pub dir: PathBuf,
    /// Optional working directory override for commands/callbacks (`None` for `--config` so they
    /// run in `options.cwd`, `Some(cfg.dir)` for auto-discovered monorepo configs).
    command_cwd: Option<PathBuf>,
    pub rules: Vec<JsRuleSpec>,
    pub warnings: Vec<String>,
    worker: Option<Arc<NodeWorker>>,
    quiet: bool,
    warned_git_add: AtomicBool,
}

impl LoadedJsConfig {
    pub fn load(
        path: &Path,
        explicit_cwd: Option<&Path>,
        options: &LoadOptions,
    ) -> Result<Self, ConfigError> {
        let quiet = options.quiet;
        let canonical = canonicalize_clean(path);
        let dir = canonical
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let worker_cwd = explicit_cwd.map_or_else(|| dir.clone(), strip_windows_verbatim_prefix);
        let command_cwd = if explicit_cwd.is_some() {
            None
        } else {
            Some(dir.clone())
        };

        let mut cmd = Command::new("node");
        cmd.current_dir(&worker_cwd)
            .args(["--input-type=module", "-e", JS_BRIDGE_SCRIPT, "--"])
            .arg(&canonical)
            .arg(if options.check { "check" } else { "fix" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|err| {
            if err.kind() == ErrorKind::NotFound {
                ConfigError::Parse {
                    path: canonical.clone(),
                    message: "JS/TS config files require `node` on PATH".to_owned(),
                }
            } else {
                ConfigError::Io {
                    path: canonical.clone(),
                    source: err,
                }
            }
        })?;

        let stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut stderr = child.stderr.take().expect("piped stderr");

        // Drain `stderr` continuously on a background thread so Node never deadlocks on a full
        // pipe buffer (and runtime logs / `console.log` redirected from user code remain visible).
        let startup_stderr = Arc::new(Mutex::new(Vec::<u8>::new()));
        let init_done = Arc::new(AtomicBool::new(false));
        let startup_stderr_ref = Arc::clone(&startup_stderr);
        let init_done_ref = Arc::clone(&init_done);
        let stderr_handle = thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if !init_done_ref.load(Ordering::Acquire) {
                    let mut cap = startup_stderr_ref
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if cap.len() < 64 * 1024 {
                        let take = (64 * 1024 - cap.len()).min(n);
                        cap.extend_from_slice(&buf[..take]);
                    }
                } else if !quiet {
                    let _ = std::io::stderr().lock().write_all(&buf[..n]);
                }
            }
        });

        let mut line = String::new();
        let read_res = stdout.read_line(&mut line);
        let n = match read_res {
            Ok(n) => n,
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stderr_handle.join();
                return Err(ConfigError::Io {
                    path: canonical,
                    source,
                });
            }
        };

        if n == 0 {
            let _ = child.wait();
            let _ = stderr_handle.join();
            let err_bytes = startup_stderr
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let err_text = String::from_utf8_lossy(&err_bytes).trim().to_owned();
            return Err(ConfigError::Parse {
                path: canonical,
                message: if err_text.is_empty() {
                    "Node.js failed to load configuration".to_owned()
                } else {
                    err_text
                },
            });
        }

        // Flush any startup `console.log`/`console.error` captured during import once init succeeds.
        init_done.store(true, Ordering::Release);
        if !quiet {
            let captured = std::mem::take(
                &mut *startup_stderr
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            );
            if !captured.is_empty() {
                let _ = std::io::stderr().lock().write_all(&captured);
            }
        }

        let init: InitResponse = serde_json::from_str(&line).map_err(|e| {
            let _ = child.kill();
            let _ = child.wait();
            ConfigError::Parse {
                path: canonical.clone(),
                message: format!("invalid output from Node.js config loader: {e}"),
            }
        })?;

        if !init.ok {
            let _ = child.wait();
            if init.empty {
                return Err(ConfigError::Empty { path: canonical });
            }
            return Err(ConfigError::Parse {
                path: canonical,
                message: init
                    .error
                    .unwrap_or_else(|| "failed to load JS/TS configuration".to_owned()),
            });
        }

        let worker = if init.needs_worker {
            let pending = Arc::new((
                Mutex::new(PendingState {
                    responses: HashMap::new(),
                    closed: false,
                }),
                Condvar::new(),
            ));
            let pending_reader = Arc::clone(&pending);
            thread::spawn(move || {
                let mut resp = String::new();
                loop {
                    resp.clear();
                    match stdout.read_line(&mut resp) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if let Ok(env) = serde_json::from_str::<ResponseEnvelope>(&resp) {
                                let (lock, cv) = &*pending_reader;
                                let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                                guard.responses.insert(env.req_id, resp.clone());
                                cv.notify_all();
                            }
                        }
                    }
                }
                let (lock, cv) = &*pending_reader;
                let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                guard.closed = true;
                cv.notify_all();
            });
            Some(Arc::new(NodeWorker {
                child: Mutex::new(Some(child)),
                stdin: Mutex::new(stdin),
                pending,
                next_req_id: AtomicU64::new(1),
                cancel: options.cancel.clone(),
            }))
        } else {
            drop(stdin);
            let _ = child.wait();
            let _ = stderr_handle.join();
            None
        };

        Ok(Self {
            path: canonical,
            dir,
            command_cwd,
            rules: init.rules,
            warnings: init.warnings,
            worker,
            quiet,
            warned_git_add: AtomicBool::new(false),
        })
    }

    pub fn has_dynamic_rules(&self) -> bool {
        self.rules.iter().any(|r| r.dynamic)
    }

    /// The task of a rule for `files`, or `None` when its function returned no commands.
    /// `arguments` are the same files as a function gets them.
    pub fn task(
        &self,
        index: usize,
        files: Vec<String>,
        arguments: &[String],
        repo_root: &Path,
        ctx: &ResolveContext<'_>,
    ) -> Result<Option<ResolvedTask>, ResolveError> {
        let steps = self.resolve_rule(index, arguments, ctx.max_arg_length)?;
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
            let dir = self.command_cwd.as_deref().unwrap_or(ctx.cwd);
            task.inputs = Some(Inputs::new(repo_root, dir, rule.inputs.clone())?);
        }
        Ok(Some(task))
    }

    fn resolve_rule(
        &self,
        index: usize,
        files: &[String],
        max_arg_length: usize,
    ) -> Result<Vec<Vec<TaskAction>>, ResolveError> {
        let raw_steps = if self.rules[index].dynamic {
            let worker = self
                .worker
                .as_ref()
                .ok_or_else(|| ResolveError::Custom("JS config worker not running".to_owned()))?;
            let req_id = worker.next_req_id.fetch_add(1, Ordering::Relaxed);
            let resp: ResolveRuleResponse = worker
                .request(
                    req_id,
                    &ResolveRuleRequest {
                        req_id,
                        op: "resolveRule",
                        index,
                        files,
                        max_arg_length,
                    },
                )
                .map_err(ResolveError::Custom)?;
            if !resp.ok {
                return Err(ResolveError::Custom(
                    resp.error
                        .unwrap_or_else(|| "JS command function failed".to_owned()),
                ));
            }
            if resp.has_git_add && !self.quiet && !self.warned_git_add.swap(true, Ordering::AcqRel)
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
                    .filter_map(|action| self.to_action(action))
                    .collect::<Vec<_>>()
            })
            .filter(|step| !step.is_empty())
            .collect())
    }

    fn to_action(&self, action: JsActionSpec) -> Option<TaskAction> {
        if let Some(id) = action.task_id {
            let worker = self.worker.as_ref()?;
            return Some(TaskAction::Callback {
                title: action.title.unwrap_or_default(),
                callback: Arc::new(JsTaskCallback {
                    id,
                    worker: Arc::clone(worker),
                }),
                cwd: self.command_cwd.clone(),
            });
        }
        let mut spec = CommandSpec::parse_command_string(&action.command?)?;
        spec.append_files = action.append_files.unwrap_or(true);
        spec.cwd.clone_from(&self.command_cwd);
        Some(TaskAction::Command(spec))
    }
}

struct JsTaskCallback {
    id: usize,
    worker: Arc<NodeWorker>,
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
        let req_id = self.worker.next_req_id.fetch_add(1, Ordering::Relaxed);
        let res: Result<RunTaskResponse, String> = self.worker.request(
            req_id,
            &RunTaskRequest {
                req_id,
                op: "runTask",
                id: self.id,
                files: &normalized,
            },
        );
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

/// Resolver wrapper for an explicitly passed JS/TS config (`--config lint-staged.config.mjs`).
pub struct ExplicitJsResolver<'a> {
    pub config: &'a LoadedJsConfig,
    pub relative: bool,
}

impl CommandResolver for ExplicitJsResolver<'_> {
    fn is_pure(&self) -> bool {
        !self.config.has_dynamic_rules()
    }

    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let mut tasks = Vec::new();
        for (index, rule) in self.config.rules.iter().enumerate() {
            let matched = ctx.matching_files(&rule.patterns())?;
            if matched.is_empty() {
                continue;
            }
            let arguments: Vec<String> = matched
                .iter()
                .map(|file| format_js_file_arg(file, self.relative))
                .collect();
            let files = matched.iter().map(|f| f.repo_path.clone()).collect();
            let task = self
                .config
                .task(index, files, &arguments, ctx.repo_root, ctx)?;
            tasks.extend(task);
        }
        Ok(tasks)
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
