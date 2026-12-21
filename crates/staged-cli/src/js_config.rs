use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use staged_core::{
    CallbackResult, CommandResolver, CommandSpec, ResolveContext, ResolveError, ResolvedTask,
    StagedFile, TaskAction, TaskCallback,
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

/// Embedded Node.js helper for loading `.lintstagedrc.{js,mjs,cjs,ts,mts,cts}`,
/// `lint-staged.config.*`, and `staged.config.*` files. Never spawned for JSON/YAML/TOML configs.
const JS_BRIDGE_SCRIPT: &str = r"
import { pathToFileURL } from 'node:url';
import { createInterface } from 'node:readline';
import { format, inspect } from 'node:util';

const configPath = process.argv[1];
const INCORRECT_BRACES = /(?<![\\$])(\{)(?:(?!(?<!\\),|\.\.|\{|\}).)*?(?<!\\)(\})/g;
const DOUBLE_BRACES = /\{\{[^}{]*\}\}/;

function fixBraces(pattern) {
  let output = `${pattern}`;
  let match = INCORRECT_BRACES.exec(output);
  while (match) {
    output = output.replace(match[0], match[0].replace('{', '').replace('}', ''));
    INCORRECT_BRACES.lastIndex = 0;
    match = INCORRECT_BRACES.exec(output);
  }
  const dbl = DOUBLE_BRACES.exec(output)?.[0];
  if (dbl) {
    output = output.replace(dbl, dbl.replace('{{', '{').replace('}}', '}'));
  }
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

function send(msg) {
  process.stdout.write(JSON.stringify(msg) + '\n');
}

let raw;
try {
  const mod = await import(pathToFileURL(configPath).href);
  raw = await (mod.default ?? mod);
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

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
for await (const line of rl) {
  if (!line.trim()) continue;
  let req;
  try {
    req = JSON.parse(line);
  } catch (err) {
    send({ ok: false, error: String(err) });
    continue;
  }
  if (req.op === 'resolveRule') {
    try {
      const prepared = await prepare(values[req.index], req.files, req.max_arg_length);
      const steps = prepared.flatMap((e) => (Array.isArray(e) ? e : [e])).map(actionsOf);
      const hasGitAdd = steps.some((step) => step.some((a) => a.command?.includes('git add')));
      send({ ok: true, steps, has_git_add: hasGitAdd });
    } catch (err) {
      send({
        ok: false,
        error: `function for '${rules[req.index].pattern}' failed: ${err instanceof Error ? err.message : inspect(err)}`,
      });
    }
  } else if (req.op === 'runTask') {
    const output = [];
    const log = (...args) => output.push(format(...args));
    try {
      await tasks[req.id].task([...req.files], { log });
      send({ ok: true, success: true, output: output.join('\n').trimEnd() });
    } catch (err) {
      log('\n%O', err);
      send({ ok: true, success: false, output: output.join('\n').trimEnd() });
    }
  }
}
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

struct NodeWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl NodeWorker {
    fn request<Req: Serialize, Res: for<'de> Deserialize<'de>>(
        &mut self,
        req: &Req,
    ) -> Result<Res, String> {
        let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("failed to talk to Node.js config worker: {e}"))?;

        let mut resp = String::new();
        let n = self
            .stdout
            .read_line(&mut resp)
            .map_err(|e| format!("failed to read from Node.js config worker: {e}"))?;
        if n == 0 {
            return Err("Node.js config worker exited unexpectedly".to_owned());
        }
        serde_json::from_str(&resp)
            .map_err(|e| format!("invalid response from Node.js config worker: {e}"))
    }
}

impl Drop for NodeWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct LoadedJsConfig {
    pub path: PathBuf,
    pub dir: PathBuf,
    pub rules: Vec<JsRuleSpec>,
    pub warnings: Vec<String>,
    worker: Option<Arc<Mutex<NodeWorker>>>,
}

impl LoadedJsConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let dir = canonical
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);

        let mut cmd = Command::new("node");
        cmd.current_dir(&dir)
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

        let mut line = String::new();
        let read_res = stdout.read_line(&mut line);
        let n = match read_res {
            Ok(n) => n,
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ConfigError::Io {
                    path: canonical,
                    source,
                });
            }
        };

        if n == 0 {
            let out = child.wait_with_output().ok();
            let stderr = out.map_or_else(String::new, |o| {
                String::from_utf8_lossy(&o.stderr).trim().to_owned()
            });
            return Err(ConfigError::Parse {
                path: canonical,
                message: if stderr.is_empty() {
                    "Node.js failed to load configuration".to_owned()
                } else {
                    stderr
                },
            });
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
            Some(Arc::new(Mutex::new(NodeWorker {
                child,
                stdin,
                stdout,
            })))
        } else {
            drop(stdin);
            let _ = child.wait();
            None
        };

        Ok(Self {
            path: canonical,
            dir,
            rules: init.rules,
            warnings: init.warnings,
            worker,
        })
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
            let resp: ResolveRuleResponse = worker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .request(&ResolveRuleRequest {
                    op: "resolveRule",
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
            if resp.has_git_add && !quiet {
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
            });
        }
        let mut spec = CommandSpec::parse_command_string(&action.command?)?;
        spec.append_files = action.append_files.unwrap_or(true);
        spec.cwd = Some(self.dir.clone());
        Some(TaskAction::Command(spec))
    }
}

struct JsTaskCallback {
    id: usize,
    worker: Arc<Mutex<NodeWorker>>,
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
        let res: Result<RunTaskResponse, String> = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .request(&RunTaskRequest {
                op: "runTask",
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

/// Resolver wrapper for an explicitly passed JS/TS config (`--config lint-staged.config.mjs`).
pub struct ExplicitJsResolver<'a> {
    pub config: &'a LoadedJsConfig,
    pub relative: bool,
    pub quiet: bool,
}

impl CommandResolver for ExplicitJsResolver<'_> {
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
