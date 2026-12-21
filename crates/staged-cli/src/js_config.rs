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
    CallbackResult, CancelToken, CommandResolver, CommandSpec, ResolveContext, ResolveError,
    ResolvedTask, StagedFile, TaskAction, TaskCallback,
};

use crate::config::ConfigError;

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

async function prepare(commands, files, maxArgLength, depth = 0) {
  const isFn = typeof commands === 'function';
  const resolved = isFn ? await commands([...files]) : commands;
  if (!isSequentialTasks(resolved, depth, !isFn)) {
    throw new Error(
      `Invalid value for '${isFn ? '[Function]' : '[Commands]'}': ${inspect(resolved)}. Commands must be strings, with at most one nested array.`
    );
  }
  if (Array.isArray(commands)) {
    const children = await Promise.all(
      commands.map((c) => prepare(c, files, maxArgLength, depth + 1))
    );
    return [children.flat()];
  }
  const toAction = (cmd) =>
    Array.isArray(cmd) ? cmd.map(toAction) : { command: String(cmd), append_files: !isFn };
  const prepared = toAction(resolved);
  const fits = (entry) =>
    Array.isArray(entry) ? entry.every(fits) : (entry.command?.length ?? 0) <= maxArgLength;
  if (!isFn || files.length <= 1 || fits(prepared)) {
    return [prepared];
  }
  const mid = Math.ceil(files.length / 2);
  const halves = await Promise.all([
    prepare(commands, files.slice(0, mid), maxArgLength, depth),
    prepare(commands, files.slice(mid), maxArgLength, depth),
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

const rules = [];
const values = [];
const tasks = [];
const warnings = [];
let usesGitAdd = false;

for (const [pattern, value] of entries) {
  if (Array.isArray(value)) {
    if (!isSequentialTasks(value)) {
      send({ ok: false, error: `invalid command list for pattern '${pattern}'` });
      process.exit(0);
    }
  } else if (isTaskObject(value)) {
    if (typeof value.title !== 'string' || typeof value.task !== 'function') {
      send({ ok: false, error: `function task for '${pattern}' must have string 'title' and function 'task'` });
      process.exit(0);
    }
  } else if (typeof value !== 'string' && typeof value !== 'function') {
    send({ ok: false, error: `invalid value for pattern '${pattern}'` });
    process.exit(0);
  }

  const fixed = fixBraces(pattern);
  if (fixed !== pattern) {
    warnings.push(`⚠ Detected incorrect braces with only single value: \`${pattern}\`. Reformatted as: \`${fixed}\``);
  }
  values.push(value);
  if (containsFunction(value)) {
    rules.push({ pattern: fixed, dynamic: true, steps: [] });
  } else if (isTaskObject(value)) {
    const id = tasks.length;
    tasks.push(value);
    rules.push({ pattern: fixed, dynamic: false, steps: [[{ task_id: id, title: value.title }]] });
  } else {
    const list = Array.isArray(value) ? value : [value];
    const steps = list.map((entry) =>
      (Array.isArray(entry) ? entry : [entry]).map((cmd) => ({ command: String(cmd), append_files: true }))
    );
    if (steps.some((step) => step.some((a) => a.command?.includes('git add')))) {
      usesGitAdd = true;
    }
    rules.push({ pattern: fixed, dynamic: false, steps });
  }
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
      const prepared = await prepare(values[req.index], req.files, req.max_arg_length);
      const steps = prepared.flatMap((e) => (Array.isArray(e) ? e : [e])).map(actionsOf);
      const hasGitAdd = steps.some((step) => step.some((a) => a.command?.includes('git add')));
      send({ req_id, ok: true, steps, has_git_add: hasGitAdd });
    } catch (err) {
      send({
        req_id,
        ok: false,
        error: `function for '${rules[req.index].pattern}' failed: ${err instanceof Error ? err.message : inspect(err)}`,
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
    pub pattern: String,
    pub dynamic: bool,
    pub steps: Vec<Vec<JsActionSpec>>,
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
    warned_git_add: AtomicBool,
}

impl LoadedJsConfig {
    pub fn load(
        path: &Path,
        explicit_cwd: Option<&Path>,
        cancel: CancelToken,
        quiet: bool,
    ) -> Result<Self, ConfigError> {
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
                cancel,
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
            warned_git_add: AtomicBool::new(false),
        })
    }

    pub fn has_dynamic_rules(&self) -> bool {
        self.rules.iter().any(|r| r.dynamic)
    }

    pub fn resolve_rule(
        &self,
        index: usize,
        files: &[String],
        max_arg_length: usize,
        quiet: bool,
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
            if resp.has_git_add && !quiet && !self.warned_git_add.swap(true, Ordering::AcqRel) {
                say!(
                    "⚠ Some of your tasks use `git add` command. Please remove it from the config since all modifications made by tasks will be automatically added to the git commit index."
                );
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
    pub quiet: bool,
}

impl CommandResolver for ExplicitJsResolver<'_> {
    fn is_pure(&self) -> bool {
        !self.config.has_dynamic_rules()
    }

    fn resolve(&self, ctx: &ResolveContext<'_>) -> Result<Vec<ResolvedTask>, ResolveError> {
        let mut tasks = Vec::new();
        for (index, rule) in self.config.rules.iter().enumerate() {
            let matched = ctx.matching_files(&rule.pattern)?;
            if matched.is_empty() {
                continue;
            }
            let fn_files: Vec<String> = matched
                .iter()
                .map(|file| format_js_file_arg(file, self.relative))
                .collect();
            let steps =
                self.config
                    .resolve_rule(index, &fn_files, ctx.max_arg_length, self.quiet)?;
            if steps.is_empty() {
                continue;
            }
            tasks.push(ResolvedTask {
                label: rule.pattern.clone(),
                steps,
                files: matched.iter().map(|f| f.repo_path.clone()).collect(),
            });
        }
        Ok(tasks)
    }
}

pub fn format_js_file_arg(file: &StagedFile, relative: bool) -> String {
    if relative {
        return file.cwd_rel_path.clone();
    }
    let path = file.abs_path.to_string_lossy();
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.into_owned()
    }
}
