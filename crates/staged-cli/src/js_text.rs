//! What the text of a JavaScript config says about its rules.
//!
//! To load such a config takes a Node.js process, which costs more time than the rest of the run.
//! Many configs are only data, so [`data`] can read them without it. For the others, it often does
//! not matter what they do: when no staged file needs the config, it only counts if a pattern starts
//! with `../`. Most configs are one object with plain keys, so [`stays_inside`] can see that there is
//! none. This module only accepts what it understands completely. Node.js loads every other config.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::string::String as Text;
use std::sync::{Arc, PoisonError, RwLock};

use serde::Deserialize;

type PackageTypeResult = Result<Option<bool>, ()>;

/// Per-run cache of ancestor `package.json` module types (`Some(true)` = ESM, `Some(false)` = CJS,
/// `None` = unspecified, `Err(())` = invalid/unreadable manifest).
#[derive(Clone, Default)]
pub struct PackageTypeCache(Arc<RwLock<HashMap<PathBuf, PackageTypeResult>>>);

/// A parsed JavaScript literal value (or constant command-returning arrow function).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsValue {
    String(Text),
    /// A command returned by a constant function (`() => 'tsc'`), which must not receive
    /// appended file arguments.
    ReturnedCommand(Text),
    Bool(bool),
    Null,
    Array(Vec<JsValue>),
    Object(Vec<(Text, JsValue)>),
}

impl JsValue {
    fn write_fuzz_json(&self, json: &mut Text) {
        match self {
            Self::String(value) => push_string(value, json),
            Self::ReturnedCommand(command) => {
                // `fuzz/configs.mjs` marks constant-function return values with leading NUL.
                let mut marked = Text::with_capacity(command.len() + 1);
                marked.push('\0');
                marked.push_str(command);
                push_string(&marked, json);
            }
            Self::Bool(true) => json.push_str("true"),
            Self::Bool(false) => json.push_str("false"),
            Self::Null => json.push_str("null"),
            Self::Array(items) => {
                json.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        json.push(',');
                    }
                    item.write_fuzz_json(json);
                }
                json.push(']');
            }
            Self::Object(entries) => write_object_fuzz_json(entries, json),
        }
    }
}

fn write_object_fuzz_json(entries: &[(Text, JsValue)], json: &mut Text) {
    json.push('{');
    for (index, (key, value)) in entries.iter().enumerate() {
        if index > 0 {
            json.push(',');
        }
        push_string(key, json);
        json.push(':');
        value.write_fuzz_json(json);
    }
    json.push('}');
}

/// A config that is only data.
pub struct Data {
    /// Top-level object entries in declaration order.
    pub entries: Vec<(Text, JsValue)>,
    /// Whether the file is a module (`export default`), not `CommonJS` (`module.exports`).
    pub is_module: bool,
    /// Whether it has types, which only a TypeScript file can have.
    pub has_types: bool,
}

impl Data {
    /// Serialize to the JSON representation expected by `fuzz/configs.mjs` and `read_configs`.
    #[allow(dead_code)]
    pub fn to_fuzz_json(&self) -> Text {
        let mut json = Text::new();
        write_object_fuzz_json(&self.entries, &mut json);
        json
    }
}

/// Reads a config without any code, except functions that always return the same commands, such as
/// `() => 'tsc'`. The text has to be valid, because Node.js does not check it.
///
/// In a file, nothing except types can be next to the config. So no code can change it, and to load
/// it has no other effect.
pub fn data(text: &str) -> Option<Data> {
    if has_rare_syntax(text) || text.contains('\0') {
        return None;
    }
    Scanner::new(text, &[]).data()
}

/// Whether Node.js can load a file with this data: a module does not know `module.exports`, and
/// `CommonJS` does not know `export`. This does not ask for a version of Node.js that lint-staged
/// supports. An older one cannot load some of these files.
pub fn node_accepts(path: &Path, data: &Data, package_types: &PackageTypeCache) -> bool {
    // A link can have another extension, and be in another package.
    let Ok(path) = std::fs::canonicalize(path) else {
        return false;
    };
    let extension = path.extension().and_then(|it| it.to_str());
    let is_typescript = matches!(extension, Some("ts" | "mts" | "cts"));
    if is_typescript && path.iter().any(|name| name == "node_modules") {
        // Node.js refuses to read types there.
        return false;
    }
    let is_module = match extension {
        Some("mjs" | "mts") => Some(true),
        Some("cjs" | "cts") => Some(false),
        Some("js" | "ts") => match package_type(&path, package_types) {
            Ok(package) => package,
            Err(()) => return false,
        },
        _ => return false,
    };
    (is_typescript || !data.has_types) && is_module.is_none_or(|it| it == data.is_module)
}

/// Whether the package of a file says that it has modules or `CommonJS`. When it says neither,
/// Node.js looks at the syntax. `Err` when the manifest may not be valid.
fn package_type(file: &Path, cache: &PackageTypeCache) -> Result<Option<bool>, ()> {
    let mut visited: Vec<PathBuf> = Vec::new();
    let mut resolved = Ok(None);

    for dir in file.ancestors().skip(1) {
        if dir.ends_with("node_modules") {
            break;
        }
        if let Some(cached) = cache
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(dir)
            .copied()
        {
            resolved = cached;
            break;
        }
        visited.push(dir.to_path_buf());
        let text = match std::fs::read(dir.join("package.json")) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                resolved = Err(());
                break;
            }
        };
        resolved = parse_package_type(&text);
        break;
    }

    if !visited.is_empty() {
        let mut guard = cache.0.write().unwrap_or_else(PoisonError::into_inner);
        for dir in visited {
            guard.insert(dir, resolved);
        }
    }
    resolved
}

/// Single-pass `package.json` parser matching Node.js's rules: validates the entire JSON object,
/// rejects non-string `"name"`/`"type"` (including `null`), and fails on duplicate `"name"` or
/// `"type"` keys without allocating a `serde_json::Value` tree.
fn parse_package_type(bytes: &[u8]) -> Result<Option<bool>, ()> {
    struct ManifestVisitor;

    impl<'de> serde::de::Visitor<'de> for ManifestVisitor {
        type Value = Option<bool>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a package.json object")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut seen_name = false;
            let mut seen_type = false;
            let mut kind = None;
            while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                match key.as_ref() {
                    "name" => {
                        if seen_name {
                            return Err(serde::de::Error::duplicate_field("name"));
                        }
                        seen_name = true;
                        let _ = map.next_value::<Text>()?;
                    }
                    "type" => {
                        if seen_type {
                            return Err(serde::de::Error::duplicate_field("type"));
                        }
                        seen_type = true;
                        let value = map.next_value::<Text>()?;
                        kind = match value.as_str() {
                            "module" => Some(true),
                            "commonjs" => Some(false),
                            _ => None,
                        };
                    }
                    _ => {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
            }
            Ok(kind)
        }
    }

    struct Manifest(Option<bool>);

    impl<'de> Deserialize<'de> for Manifest {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_map(ManifestVisitor).map(Self)
        }
    }

    let text = std::str::from_utf8(bytes).map_err(|_| ())?;
    serde_json::from_str::<Manifest>(text)
        .map(|manifest| manifest.0)
        .map_err(|_| ())
}

/// Whether the text proves that no pattern of the config starts with `../`: the config is a
/// function, or an object that has all its patterns in the text. When the text is not valid, there
/// are no patterns at all.
///
/// This does not expect another module to change what the config exports, or code before the export
/// to do that later through the module cache.
pub fn stays_inside(text: &str) -> bool {
    let exports = &["module", "exports", "export"];
    !has_rare_syntax(text) && Scanner::new(text, exports).module().is_some()
}

/// Rare ways to end a line and to start a comment.
fn has_rare_syntax(text: &str) -> bool {
    let rare = ["\u{2028}", "\u{2029}", "<!--", "-->"];
    rare.iter().any(|rare| text.contains(rare))
}

#[derive(Clone, Copy, PartialEq)]
enum Token<'a> {
    /// A name, a keyword, or a number.
    Word(&'a str),
    /// The text between the quotes.
    String(&'a str),
    /// The text between the backticks.
    Template(&'a str),
    RegularExpression,
    Arrow,
    Mark(u8),
    End,
}

use Token::{Arrow, End, Mark, RegularExpression, String, Template, Word};

/// Reads tokens. Every method returns `None` for text that proves nothing. Nothing can be read after
/// that.
struct Scanner<'a> {
    text: &'a str,
    at: usize,
    /// Whether a line ends before the last token.
    is_on_new_line: bool,
    /// Whether an expression can end with the last token. Then a slash after it is a division.
    ends_value: Option<bool>,
    /// Whether the name of a property comes next.
    is_before_name: bool,
    /// Words to count.
    counted: &'a [&'a str],
    /// How often the text up to here has one of these words.
    mentions: usize,
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str, counted: &'a [&'a str]) -> Self {
        Self {
            text,
            at: 0,
            is_on_new_line: false,
            ends_value: Some(false),
            is_before_name: false,
            counted,
            mentions: 0,
        }
    }

    fn data(&mut self) -> Option<Data> {
        let mut data = Data {
            entries: Vec::new(),
            is_module: true,
            has_types: false,
        };
        let mut token = self.next()?;
        if token == String("use strict") {
            token = self.next()?;
            token = self.next_statement(token)?;
        }
        while token == Word("import") {
            data.has_types = true;
            token = self.type_import()?;
            token = self.next_statement(token)?;
        }
        let mut constant = None;
        if token == Word("const") {
            constant = Some(self.next()?);
            if !matches!(constant, Some(Word(name)) if is_name(name)) {
                return None;
            }
            token = self.next()?;
            if token == Mark(b':') {
                data.has_types = true;
                let first = self.next()?;
                token = self.type_name(first)?;
            }
            if token != Mark(b'=') {
                return None;
            }
            let first = self.next()?;
            data.entries = self.object(first, 0)?;
            token = self.types(&mut data.has_types)?;
            token = self.next_statement(token)?;
        }
        data.is_module = match token {
            Word("export") if self.next()? == Word("default") => true,
            Word("module") if self.next()? == Mark(b'.') => {
                if self.next()? != Word("exports") || self.next()? != Mark(b'=') {
                    return None;
                }
                false
            }
            _ => return None,
        };
        let first = self.next()?;
        match constant {
            Some(constant) if first == constant => {}
            Some(_) => return None,
            None => data.entries = self.object(first, 0)?,
        }
        token = self.types(&mut data.has_types)?;
        (self.next_statement(token)? == End).then_some(data)
    }

    /// Parses an object without code, which starts with `first`.
    fn object(&mut self, first: Token<'a>, depth: usize) -> Option<Vec<(Text, JsValue)>> {
        if first != Mark(b'{') {
            return None;
        }
        // As in JavaScript, the last one of several equal keys counts, in the place of the first.
        // The values before it can be wrong.
        let mut entries: Vec<(Text, JsValue)> = Vec::new();
        let mut places: HashMap<Text, usize> = HashMap::new();
        loop {
            let key = match self.next()? {
                Mark(b'}') => break,
                Word(key) if !key.starts_with(|char: char| char.is_ascii_digit()) => key.to_owned(),
                String(key) => unescape(key)?,
                _ => return None,
            };
            // JavaScript gives a special meaning to some keys, and puts numbers first.
            let is_special = matches!(&*key, "__proto__" | "__esModule" | "then")
                || !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_digit());
            if is_special || self.next()? != Mark(b':') {
                return None;
            }
            // Without a name, `files` can be a wrong option, which Node.js explains. In a named rule,
            // only two options have commands.
            let has_commands = match depth {
                0 => key != "files",
                1 => matches!(&*key, "fix" | "check"),
                _ => false,
            };
            let first = self.next()?;
            let value = self.value(first, depth + 1, has_commands.then_some(0))?;
            match places.entry(key) {
                Entry::Occupied(place) => entries[*place.get()].1 = value,
                Entry::Vacant(place) => {
                    entries.push((place.key().clone(), value));
                    place.insert(entries.len() - 1);
                }
            }
            match self.next()? {
                Mark(b',') => {}
                Mark(b'}') => break,
                _ => return None,
            }
        }
        Some(entries)
    }

    /// Parses a value that starts with `first`. For commands, `lists` says how many lists
    /// they are in.
    fn value(&mut self, first: Token<'a>, depth: usize, lists: Option<usize>) -> Option<JsValue> {
        // No config has more, for example in `{ lint: { fix: ['a', ['b']] } }`.
        const MAX_DEPTH: usize = 4;
        if depth > MAX_DEPTH {
            return None;
        }
        match first {
            String(_) | Template(_) => Some(JsValue::String(text_of(first)?)),
            Word("true") => Some(JsValue::Bool(true)),
            Word("false") => Some(JsValue::Bool(false)),
            Word("null") => Some(JsValue::Null),
            Mark(b'{') => self.object(first, depth).map(JsValue::Object),
            Mark(b'[') => {
                let lists = lists.map(|lists| lists + 1);
                self.list(|scanner, first| scanner.value(first, depth + 1, lists))
                    .map(JsValue::Array)
            }
            _ => self.constant_function(first, lists?),
        }
    }

    /// Parses a list after its opening bracket.
    fn list(
        &mut self,
        mut read: impl FnMut(&mut Self, Token<'a>) -> Option<JsValue>,
    ) -> Option<Vec<JsValue>> {
        let mut items = Vec::new();
        loop {
            let first = self.next()?;
            if first == Mark(b']') {
                break;
            }
            items.push(read(self, first)?);
            match self.next()? {
                Mark(b',') => {}
                Mark(b']') => break,
                _ => return None,
            }
        }
        Some(items)
    }

    /// Parses the commands of a function that starts with `first`, if it always returns the same
    /// ones: `() => 'tsc'`, or `() => { return 'tsc'; }`.
    fn constant_function(&mut self, first: Token<'a>, lists: usize) -> Option<JsValue> {
        let is_parameter = |token| matches!(token, Word(name) if is_name(name));
        let mut token = first;
        if token == Word("async") {
            token = self.next()?;
            if self.is_on_new_line {
                return None;
            }
        }
        if token == Mark(b'(') {
            token = self.next()?;
            if is_parameter(token) {
                token = self.next()?;
            }
            if token != Mark(b')') {
                return None;
            }
        } else if !is_parameter(token) {
            return None;
        }
        if self.next()? != Arrow || self.is_on_new_line {
            return None;
        }
        token = self.next()?;
        if token != Mark(b'{') {
            return self.returned(token, lists);
        }
        if self.next()? != Word("return") {
            return None;
        }
        token = self.next()?;
        // Otherwise the statement ends before the value.
        if self.is_on_new_line {
            return None;
        }
        let value = self.returned(token, lists)?;
        token = self.next()?;
        if token == Mark(b';') {
            token = self.next()?;
        }
        (token == Mark(b'}')).then_some(value)
    }

    /// Parses commands that a function in this many `lists` returns. It only runs when files match,
    /// so wrong commands do not matter before. Node.js also decides what it means to return nothing.
    fn returned(&mut self, first: Token<'a>, lists: usize) -> Option<JsValue> {
        if first == Mark(b'[') && lists < 2 {
            let items = self.list(|scanner, first| scanner.returned(first, lists + 1))?;
            return (!items.is_empty()).then_some(JsValue::Array(items));
        }
        let command = text_of(first).filter(|command| !command.trim().is_empty())?;
        Some(JsValue::ReturnedCommand(command))
    }

    /// The first token of the next statement, when a statement can end before `token`.
    fn next_statement(&mut self, token: Token<'a>) -> Option<Token<'a>> {
        match token {
            Mark(b';') => self.next(),
            End => Some(End),
            // In any other case, the expression goes on.
            Word(word) if self.is_on_new_line && !matches!(word, "in" | "instanceof") => {
                Some(token)
            }
            _ => None,
        }
    }

    /// `import type { Configuration } from 'lint-staged'`, after the first word. Returns the token
    /// after it. Node.js does not load that module.
    fn type_import(&mut self) -> Option<Token<'a>> {
        if self.next()? != Word("type") {
            return None;
        }
        match self.next()? {
            Word(name) if is_type_name(name) => {}
            Mark(b'{') => loop {
                match self.next()? {
                    Mark(b'}') => break,
                    Word(name) if is_type_name(name) => {}
                    _ => return None,
                }
                match self.next()? {
                    Mark(b',') => {}
                    Mark(b'}') => break,
                    _ => return None,
                }
            },
            _ => return None,
        }
        if self.next()? != Word("from") {
            return None;
        }
        self.module_name()?;
        self.next()
    }

    /// The module of a type. Its text has to be valid too.
    fn module_name(&mut self) -> Option<()> {
        matches!(self.next()?, String(name) if !name.contains('\\')).then_some(())
    }

    /// The types after a value, such as `satisfies Configuration`. Returns the token after them.
    fn types(&mut self, has_types: &mut bool) -> Option<Token<'a>> {
        let mut token = self.next()?;
        while !self.is_on_new_line && matches!(token, Word("as" | "satisfies")) {
            *has_types = true;
            token = match self.next()? {
                Word("const") if token == Word("as") => self.next()?,
                first => self.type_name(first)?,
            };
        }
        Some(token)
    }

    /// The name of a type that starts with `first`, such as `Configuration` or
    /// `import('lint-staged').Configuration`. Returns the token after it.
    fn type_name(&mut self, first: Token<'a>) -> Option<Token<'a>> {
        let mut token = match first {
            Word("import") => {
                if self.next()? != Mark(b'(') {
                    return None;
                }
                self.module_name()?;
                match (self.next()?, self.next()?) {
                    (Mark(b')'), dot @ Mark(b'.')) => dot,
                    _ => return None,
                }
            }
            Word(name) if is_type_name(name) => self.next()?,
            _ => return None,
        };
        while token == Mark(b'.') {
            token = match self.next()? {
                Word(name) if is_type_name(name) => self.next()?,
                _ => return None,
            };
        }
        Some(token)
    }

    /// Everything before the statement that exports the config, and that statement. It has to be the
    /// last one, because code after it could change the config.
    fn module(&mut self) -> Option<()> {
        let mut previous = Mark(b';');
        let mut constants = Vec::new();
        loop {
            let token = self.next()?;
            match token {
                Word("const") => constants.push(self.at),
                Word("export") => {
                    // Another export can be the default one too, or make a promise of the module.
                    let is_only = self.next()? == Word("default") && self.mentions == 1;
                    if !is_only {
                        return None;
                    }
                    return self.config(&constants);
                }
                Word("module") => {
                    // In `rules = module.exports = {}`, something else gets the value too.
                    let is_statement = match previous {
                        Arrow => false,
                        Mark(mark) => b";)]}".contains(&mark),
                        _ => true,
                    };
                    if !is_statement {
                        return None;
                    }
                    let is_export = self.next()? == Mark(b'.')
                        && self.next()? == Word("exports")
                        && self.next()? == Mark(b'=');
                    if !is_export {
                        return None;
                    }
                    // Nothing else in the file has the module or its exports.
                    let is_only = self.mentions == 2;
                    return if is_only {
                        self.config(&constants)
                    } else {
                        None
                    };
                }
                _ => self.skip(token)?,
            }
            previous = match token {
                Mark(b'(') => Mark(b')'),
                Mark(b'[') => Mark(b']'),
                Mark(b'{') => Mark(b'}'),
                _ => token,
            };
        }
    }

    /// An exported value: rules, or a function that gets all files. `constants` says where the
    /// declarations of constants start.
    fn config(&mut self, constants: &[usize]) -> Option<()> {
        match self.next()? {
            Mark(b'{') => self.rules()?,
            Word(name) if self.is_constant_with_rules(name, constants) => {}
            first => {
                if self.function(first, false)? {
                    return self.rest_of_arrow_function();
                }
            }
        }
        // The value can be a part of something larger, such as `{}.rules`.
        let mut token = self.types(&mut false)?;
        if token == Mark(b';') {
            token = self.next()?;
        }
        (token == End).then_some(())
    }

    /// Whether `name` is a constant with rules, and no other code uses it, which could change them.
    fn is_constant_with_rules(&self, name: &str, constants: &[usize]) -> bool {
        // `eval` can use every name.
        let counted = &[name, "eval"];
        let mut all = Scanner::new(self.text, counted);
        while all.next().is_some_and(|token| token != End) {}
        // One is the declaration, and one the export.
        all.mentions == 2
            && constants.iter().any(|&at| {
                let mut declaration = Scanner::new(self.text, &[]);
                declaration.at = at;
                declaration.constant_with_rules(name).is_some()
            })
    }

    /// The declaration of a constant with rules, after `const`.
    fn constant_with_rules(&mut self, name: &str) -> Option<()> {
        if self.next()? != Word(name) {
            return None;
        }
        let mut token = self.next()?;
        if token == Mark(b':') {
            let first = self.next()?;
            token = self.type_name(first)?;
        }
        if token != Mark(b'=') || self.next()? != Mark(b'{') {
            return None;
        }
        self.rules()?;
        token = self.types(&mut false)?;
        self.next_statement(token).map(|_| ())
    }

    /// Goes on to the end of the text. The function ends where another statement could start.
    fn rest_of_arrow_function(&mut self) -> Option<()> {
        let body = self.next()?;
        self.skip(body)?;
        let is_block = body == Mark(b'{');
        loop {
            match self.next()? {
                End => return Some(()),
                Mark(b';') => return (self.next()? == End).then_some(()),
                _ if is_block || self.is_on_new_line => return None,
                token => self.skip(token)?,
            }
        }
    }

    /// The rules of a config, after the opening bracket.
    fn rules(&mut self) -> Option<()> {
        loop {
            match self.next()? {
                Mark(b'}') => return Some(()),
                // An object with `then` is a promise, which can stand for anything. With `__esModule`, the
                // rules are in `default`.
                Word(key) | String(key) if matches!(key, "then" | "__proto__" | "__esModule") => {
                    return None;
                }
                Word(_) => {}
                String(pattern) if stays(pattern) => {}
                _ => return None,
            }
            let end = match self.next()? {
                Mark(b'(') => self.method()?,
                Mark(b':') => self.rule()?,
                _ => return None,
            };
            match end {
                Mark(b',') => {}
                Mark(b'}') => return Some(()),
                _ => return None,
            }
        }
    }

    /// The value of a rule. Returns the token after it.
    fn rule(&mut self) -> Option<Token<'a>> {
        match self.next()? {
            String(_) | Template(_) => {}
            open @ Mark(b'[') => self.skip(open)?,
            Mark(b'{') => self.named_rule()?,
            first => {
                if self.function(first, true)? {
                    return self.rest_of_value();
                }
            }
        }
        self.next()
    }

    /// The options of a named rule, after the opening bracket. `files` has its patterns.
    fn named_rule(&mut self) -> Option<()> {
        loop {
            let is_files = match self.next()? {
                Mark(b'}') => return Some(()),
                // The prototype can have `files`.
                Word("__proto__") | String("__proto__") => return None,
                Word(option) => option == "files",
                String(option) if !option.contains('\\') => option == "files",
                _ => return None,
            };
            let end = match self.next()? {
                Mark(b':') if is_files => {
                    self.patterns()?;
                    self.next()?
                }
                Mark(b':') => self.rest_of_value()?,
                Mark(b'(') if !is_files => self.method()?,
                end if !is_files => end,
                _ => return None,
            };
            match end {
                Mark(b',') => {}
                Mark(b'}') => return Some(()),
                _ => return None,
            }
        }
    }

    /// A pattern, or a list of them.
    fn patterns(&mut self) -> Option<()> {
        match self.next()? {
            String(pattern) if stays(pattern) => return Some(()),
            Mark(b'[') => {}
            _ => return None,
        }
        loop {
            match self.next()? {
                String(pattern) if stays(pattern) => {}
                Mark(b',') => {}
                Mark(b']') => return Some(()),
                _ => return None,
            }
        }
    }

    /// The parameters and the body of a method, after the first bracket. Returns the token after it.
    fn method(&mut self) -> Option<Token<'a>> {
        self.skip(Mark(b'('))?;
        match self.next()? {
            body @ Mark(b'{') => self.skip(body)?,
            _ => return None,
        }
        self.next()
    }

    /// A function that starts with `first`. Returns whether it is an arrow function, of which this
    /// does not read the body. With a name, other code can give the function a `then`.
    fn function(&mut self, first: Token<'a>, can_have_name: bool) -> Option<bool> {
        let mut token = first;
        if token == Word("async") {
            token = self.next()?;
            // Otherwise it is a variable, and the statement ends.
            if self.is_on_new_line {
                return None;
            }
        }
        match token {
            Word("function") => {
                token = self.next()?;
                if token == Mark(b'*') {
                    token = self.next()?;
                }
                if can_have_name && matches!(token, Word(_)) {
                    token = self.next()?;
                }
                if token != Mark(b'(') {
                    return None;
                }
                self.skip(token)?;
                let body = self.next()?;
                if body != Mark(b'{') {
                    return None;
                }
                self.skip(body)?;
                return Some(false);
            }
            // `async => {}`
            Arrow if first == Word("async") => return Some(true),
            Mark(b'(') => self.skip(token)?,
            Word(_) => {}
            _ => return None,
        }
        (self.next()? == Arrow).then_some(true)
    }

    /// Goes on to the end of a value in an object, and returns the token after it.
    fn rest_of_value(&mut self) -> Option<Token<'a>> {
        loop {
            match self.next()? {
                end @ Mark(b',' | b'}') => return Some(end),
                token => self.skip(token)?,
            }
        }
    }

    /// Goes on to the end of what `token` starts: a closing bracket, or the token itself.
    fn skip(&mut self, token: Token<'a>) -> Option<()> {
        match token {
            Mark(b'(' | b'[' | b'{') => {}
            Mark(b')' | b']' | b'}') | End => return None,
            _ => return Some(()),
        }
        let mut depth = 1;
        while depth > 0 {
            match self.next()? {
                Mark(b'(' | b'[' | b'{') => depth += 1,
                Mark(b')' | b']' | b'}') => depth -= 1,
                End => return None,
                _ => {}
            }
        }
        Some(())
    }

    fn byte(&self, ahead: usize) -> Option<u8> {
        self.text.as_bytes().get(self.at + ahead).copied()
    }

    fn next(&mut self) -> Option<Token<'a>> {
        let token = self.token()?;
        self.ends_value = match token {
            Word("return") if !self.is_before_name => Some(false),
            // A keyword can be here too, such as in `typeof /x/`.
            Word(word) => (!is_reserved(word)).then_some(true),
            String(_) | Template(_) | RegularExpression | Mark(b']') => Some(true),
            Arrow | Mark(b'(' | b'[' | b',' | b';' | b':' | b'=' | b'?' | b'&' | b'|') => {
                Some(false)
            }
            // In TypeScript, `!` can also be after a value. On a new line, it can start a statement.
            Mark(b'!') if self.is_on_new_line && self.ends_value == Some(true) => None,
            Mark(b'!') => self.ends_value,
            // A block or an object, a condition or a value, `x++` or `x + y`.
            _ => None,
        };
        self.is_before_name = matches!(token, Mark(b'.' | b'#'));
        Some(token)
    }

    fn token(&mut self) -> Option<Token<'a>> {
        let end_of_last = self.at;
        let first = loop {
            match (self.byte(0), self.byte(1)) {
                (None, _) => return Some(End),
                (Some(b' ' | b'\t' | b'\r' | b'\n'), _) => self.at += 1,
                (Some(b'/'), Some(b'/')) => {
                    let rest = &self.text[self.at..];
                    self.at += rest.find(['\r', '\n']).unwrap_or(rest.len());
                }
                (Some(b'/'), Some(b'*')) => self.at += self.text[self.at + 2..].find("*/")? + 4,
                // A regular expression can have any quote or bracket.
                // On a new line, it can also start a statement, for example after `let x`.
                (Some(b'/'), _) if self.ends_value? => {
                    if self.text[end_of_last..self.at].contains(['\r', '\n']) {
                        return None;
                    }
                    break b'/';
                }
                (Some(b'/'), _) => return self.regular_expression(),
                (Some(first), _) => break first,
            }
        };
        let start = self.at;
        self.is_on_new_line = self.text[end_of_last..start].contains(['\r', '\n']);
        self.at += 1;
        match first {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'$' => {
                while self
                    .byte(0)
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || b"_$".contains(&byte))
                {
                    self.at += 1;
                }
                let word = &self.text[start..self.at];
                if self.counted.contains(&word) {
                    self.mentions += 1;
                }
                Some(Word(word))
            }
            b'\'' | b'"' => loop {
                let byte = self.byte(0)?;
                self.at += 1;
                match byte {
                    b'\\' => self.at += 1,
                    b'\r' | b'\n' => return None,
                    _ if byte == first => return self.text.get(start + 1..self.at - 1).map(String),
                    _ => {}
                }
            },
            b'`' => loop {
                let byte = self.byte(0)?;
                self.at += 1;
                match byte {
                    b'\\' => self.at += 1,
                    b'`' => return self.text.get(start + 1..self.at - 1).map(Template),
                    b'$' if self.byte(0) == Some(b'{') => {
                        self.at += 1;
                        self.ends_value = Some(false);
                        self.skip(Mark(b'{'))?;
                    }
                    _ => {}
                }
            },
            b'=' if self.byte(0) == Some(b'>') => {
                self.at += 1;
                Some(Arrow)
            }
            // An escape in a name, or a space that is not ASCII.
            b'\\' | 0x80.. => None,
            mark => Some(Mark(mark)),
        }
    }

    /// Goes on to the end of a regular expression.
    fn regular_expression(&mut self) -> Option<Token<'a>> {
        let mut is_in_class = false;
        loop {
            self.at += 1;
            if self.byte(0)? == b'\\' {
                self.at += 1;
                // What comes after the backslash is a part of the text, unless the line ends.
                if !matches!(self.byte(0)?, b'\r' | b'\n') {
                    continue;
                }
            }
            match self.byte(0)? {
                b'\r' | b'\n' => return None,
                b'[' => is_in_class = true,
                b']' => is_in_class = false,
                b'/' if !is_in_class => break,
                _ => {}
            }
        }
        self.at += 1;
        while self
            .byte(0)
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        {
            self.at += 1;
        }
        Some(RegularExpression)
    }
}

/// The value of a string, or of a template without code.
fn text_of(token: Token) -> Option<Text> {
    match token {
        String(raw) => unescape(raw),
        // A line of a template always ends with `\n`.
        Template(raw) if !raw.contains("${") && !raw.contains('\r') => unescape(raw),
        _ => None,
    }
}

/// The value of a string or a template from its text. `None` for escapes that no config needs.
fn unescape(raw: &str) -> Option<Text> {
    let mut value = Text::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(char) = chars.next() {
        value.push(match char {
            '\\' => match chars.next()? {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'v' => '\u{b}',
                // The number of a character, or a line that goes on.
                '0'..='9' | 'x' | 'u' | '\r' | '\n' => return None,
                char => char,
            },
            char => char,
        });
    }
    Some(value)
}

fn push_string(value: &str, json: &mut Text) {
    json.push_str(&serde_json::Value::from(value).to_string());
}

/// Whether a constant can have this name in every file.
fn is_name(word: &str) -> bool {
    let is_in_scope = matches!(
        word,
        "module" | "exports" | "require" | "__filename" | "__dirname" | "undefined"
    );
    !is_in_scope && !is_reserved(word) && !word.starts_with(|char: char| char.is_ascii_digit())
}

/// Whether this is the name of a type for sure. The words with a meaning in types are not.
fn is_type_name(word: &str) -> bool {
    word.starts_with(|char: char| char.is_ascii_uppercase())
}

/// Whether the word can be something else than a name, at least in some places.
fn is_reserved(word: &str) -> bool {
    const WORDS: &str = "arguments as async await break case catch class const continue debugger \
        default delete do else enum eval export extends false finally for function if implements \
        import in instanceof interface let new null of package private protected public return \
        satisfies static super switch this throw true try typeof var void while with yield";
    WORDS.split(' ').any(|reserved| reserved == word)
}

/// Whether the text between two quotes is a pattern that cannot match files outside a directory.
fn stays(pattern: &str) -> bool {
    // Like lint-staged, `staged` removes braces around a single value.
    let mut start = pattern.chars().filter(|char| !"{}".contains(*char));
    let is_parent = start.next() == Some('.') && start.next() == Some('.');
    !is_parent && !pattern.contains('\\')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_configs_stay_inside() {
        for text in [
            "export default { '*.ts': 'eslint' }",
            "export default { \"*.ts\": ['eslint --fix', ['a', 'b']], '*.md': \"x\", }\n",
            "/** @type {import('lint-staged').Configuration} */\nmodule.exports = {\n  '*': 'x',\n};\n",
            "'use strict'\nconst { join } = require('../shared')\nmodule.exports = { '*': () => join('..', 'x') }",
            "import x from '../shared.js'\n// it's here\nexport default { 'a/**': [x, `${x} '`], b: x => x }",
            "export default { '*': (files) => { return `${files.map((f) => `'${f}'`)}, }` }, 'b': 'c' }",
            "export default { '*': async (files) => files.length > 9 ? 'a' : ['b', files], 'b': async f => f }",
            "export default { '*': function (files) { return '..' }, 'b'(files) { return [] } }",
            "export default { '*': { title: '../x', task: async (files) => { throw files } } }",
            "export default { lint: { files: ['*.ts', '!../x'], fix: ['../x', y], check, inputs: ['../z'] } }",
            "export default { lint: { files: '*.ts', check() { return '../x' } } }",
            "export default (files) => ['../x', files]",
            "export default async files => files",
            "const x = 1\nexport default async function (files) { return '../x' }\n// The end.",
            "export default (files) => { return files.map((file) => `x ${file}`) };",
            "const { join } = require('path')\nmodule.exports = { '*.{ts,tsx}': 'x', '.{a,b}/*': 'y' }",
            "if (x) { y() }\nmodule.exports = { '*': 'x' }",
            "module.exports = function (files) { return ['../x'] }",
            "export default { '*': 'x' } satisfies Config;",
            "export default { '*': 'x' } as const satisfies LintStaged.Configuration",
            "import type { Configuration } from 'lint-staged'\nconst a = 1\nexport default {} ",
            // A constant that nothing else uses.
            "const config = { '*': (f) => f }\nexport default config",
            "const a = 1; const config = { '*': [a] }; const b = { a }.x; module.exports = config",
            "const config = { '*': () => 'x' };\nmodule.exports = config;",
            "const config: Configuration = { '*': (f) => f };\n\nexport default config;",
            "const a: import('lint-staged').Configuration = { '*': (f) => f }\nexport default a",
            "const a = { '*': (f) => f } satisfies Configuration\nexport default a as Configuration",
            "function lint(f) { return f }\nconst a = { '*': lint(1) }\nconst b = { '*': [lint] }\nexport default b",
            // Regular expressions and divisions.
            "export default { '*': (f) => f.filter((f) => !/^'[/`]\\/{/.test(f)) }",
            "const x = /[\"/]/g, y = 4 / x / 2\nexport default { '*': (f) => { return /'/.test(f) } }",
            "const n = files.length / 2\nexport default { '*': (f) => [f[0] / 2, 1 / 2, `a` / 2] }",
        ] {
            assert!(stays_inside(text), "{text}");
        }
    }

    #[test]
    fn a_config_that_is_only_data_becomes_json() {
        let plain = r#"{"*":"x"}"#;
        for (text, json) in [
            ("export default { '*': 'x' }", plain),
            ("module.exports = {'*':\"x\",};\n", plain),
            ("'use strict'\n\nmodule.exports = { '*': `x` }", plain),
            ("\"use strict\"; module.exports = { '*': 'x' }", plain),
            (
                "// @ts-check\n/** @type {import('lint-staged').Configuration} */\nexport default { '*': 'x' } // The end.",
                plain,
            ),
            (
                "const config = { '*': 'x' };\nexport default config;\n",
                plain,
            ),
            ("const a$1 = { '*': 'x' }\nmodule.exports = a$1", plain),
            (
                "export default { \"*.{ts,js}\": ['a', [\"b 'c'\", `d`]], default: [], '': 'e' }",
                r#"{"*.{ts,js}":["a",["b 'c'","d"]],"default":[],"":"e"}"#,
            ),
            (
                "export default { a: null, b: 'x', 'a': { files: 'y', fix: 'z', files: 'v' } }",
                r#"{"a":{"files":"v","fix":"z"},"b":"x"}"#,
            ),
            (
                "export default { lint: { files: ['*.ts', '!a'], fix: null, passFiles: false } }",
                r#"{"lint":{"files":["*.ts","!a"],"fix":null,"passFiles":false}}"#,
            ),
            (
                r#"export default { '\\*': 'a \'b\' "c" \"d\" \t\d', "é": `\`
  x\`` }"#,
                r#"{"\\*":"a 'b' \"c\" \"d\" \td","é":"`\n  x`"}"#,
            ),
        ] {
            let data = data(text).expect(text);
            assert_eq!(data.to_fuzz_json(), json, "{text}");
            assert_eq!(data.is_module, text.contains("export "), "{text}");
            assert!(!data.has_types, "{text}");
        }
        // Functions that always return the same commands.
        for (value, json) in [
            ("() => 'x'", r#""\u0000x""#),
            ("(files) => `x y`", r#""\u0000x y""#),
            ("_ => 'x'", r#""\u0000x""#),
            ("async () => 'x'", r#""\u0000x""#),
            ("async files => 'x'", r#""\u0000x""#),
            ("() => { return 'x' }", r#""\u0000x""#),
            ("() =>\n{\n return 'x';\n}", r#""\u0000x""#),
            (
                "() => ['x', ['y', 'z',]]",
                r#"["\u0000x",["\u0000y","\u0000z"]]"#,
            ),
            ("['x', () => 'y']", r#"["x","\u0000y"]"#),
            ("['x', () => ['y', 'z']]", r#"["x",["\u0000y","\u0000z"]]"#),
            ("['x', ['y', () => 'z']]", r#"["x",["y","\u0000z"]]"#),
            (
                "{ files: 'x', check: () => 'y', fix: ['z', () => 'z'] }",
                r#"{"files":"x","check":"\u0000y","fix":["z","\u0000z"]}"#,
            ),
        ] {
            let text = format!("export default {{ '*': {value} }}");
            let data = data(&text).expect(&text);
            assert_eq!(data.to_fuzz_json(), format!(r#"{{"*":{json}}}"#), "{text}");
        }
        for text in [
            "import type { Configuration } from 'lint-staged'\nexport default { '*': 'x' } satisfies Configuration",
            "import type Config from 'x';\nconst config: Config = { '*': 'x' }\nexport default config",
            "const config: import('lint-staged').Configuration = { '*': 'x' };\nexport default config;",
            "export default { '*': 'x' } as const satisfies LintStaged.Configuration;",
        ] {
            let data = data(text).expect(text);
            assert_eq!(data.to_fuzz_json(), plain, "{text}");
            assert!(data.has_types, "{text}");
        }
    }

    #[test]
    fn a_config_with_code_is_not_data() {
        for text in [
            "",
            "export default {",
            "export default 'x'",
            "export default ['x']",
            "export default ({ '*': 'x' })",
            "export default { '*': 'x' }, 1",
            "export default { '*': 'x' };;",
            "export default { '*': 'x' } }",
            "export default { '*': 'x' }\nconst x = 1",
            "export default { '*': 'x' }.y",
            "export default { '*': 'x' }\n['*']",
            "export default defineConfig({ '*': 'x' })",
            "export default { '*': x }",
            "export default { '*'() { return 'x' } }",
            "export default { '*': function () { return 'x' } }",
            "export default { '*': (files) => files }",
            "export default { '*': (files) => `x ${files}` }",
            "export default { '*': (files) => ['x', ...files] }",
            "export default { '*': (files) => ['x', files] }",
            "export default { '*': () => 'x' + 'y' }",
            "export default { '*': () => 'x'.y }",
            "export default { '*': () => ('x') }",
            "export default { '*': () => x() }",
            "export default { '*': () => () => 'x' }",
            "export default { '*': () => 'x' || 'y' }",
            "export default { '*': () => { 'x' } }",
            "export default { '*': () => { return\n'x' } }",
            "export default { '*': () => { return /*\n*/ 'x' } }",
            "export default { '*': () => { return 'x', 'y' } }",
            "export default { '*': () => { return 'x' ) }",
            "export default { '*': () => { return 'x' + y } }",
            "export default { '*': () => { y(); return 'x' } }",
            "export default { '*': () => { return 'x'; y() } }",
            "export default { '*': ()\n=> 'x' }",
            "export default { '*': async\n() => 'x' }",
            "export default { '*': ([files]) => 'x' }",
            "export default { '*': (files = y()) => 'x' }",
            "export default { '*': (default) => 'x' }",
            "export default { '*': (files: string[]) => 'x' }",
            "export default { '*': (() => 'x')() }",
            // Node.js only calls the function when files match, and decides what the commands mean.
            "export default { '*': () => '' }",
            "export default { '*': () => [] }",
            "export default { '*': () => ['x', ' '] }",
            "export default { '*': () => ['x', []] }",
            "export default { '*': () => [['x', ['y']]] }",
            "export default { '*': [() => ['x', ['y']]] }",
            "export default { '*': [['x', () => ['y']]] }",
            "export default { '*': () => true }",
            "export default { '*': () => ({ files: 'x', fix: 'y' }) }",
            // These options have no commands.
            "export default { lint: { files: () => 'x', fix: 'y' } }",
            "export default { lint: { files: ['x', () => 'x'], fix: 'y' } }",
            "export default { lint: { files: 'x', check: 'y', inputs: () => 'z' } }",
            "export default { lint: { files: 'x', check: { fix: () => 'z' } } }",
            "export default { files: () => 'x', check: 'y' }",
            "export default { lint: { title: 'x', task: () => 'y' } }",
            "export default { '*': '\0x' }",
            "export default { '*': 'x' + 'y' }",
            "export default { '*': 'x'.y }",
            "export default { '*': ('x') }",
            "export default { '*': `x ${y}` }",
            "export default { '*': `x\r\ny` }",
            "export default { '*': /x/ }",
            "export default { '*': 'x', /x/: 'y' }",
            "export default { '*': 3 }",
            "export default { '*': undefined }",
            "export default { '*': ['x',,] }",
            "export default { '*': ['x' 'y'] }",
            "export default { '*': ['x', ...y] }",
            "export default { '*': [[[[['x']]]]] }",
            "export default { '*': 'x',, }",
            "export default { '*': 'x' 'y': 'z' }",
            "export default { '*' }",
            "export default { x }",
            "export default { ...x }",
            "export default { [x]: 'x' }",
            "export default { `x`: 'x' }",
            // Keys with another meaning, and keys that JavaScript puts in another order.
            "export default { __proto__: { '*': 'x' } }",
            "export default { '__proto__': 'x', '*': 'x' }",
            "export default { then: 'x' }",
            "export default { __esModule: 'x', default: 'y' }",
            "export default { a: 'x', 1: 'y' }",
            "export default { a: 'x', '1': 'y' }",
            "export default { a: 'x', 1e3: 'y' }",
            "export default { a: 'x', 0x10: 'y' }",
            // Escapes that no config needs.
            "export default { '*': '\\x41' }",
            "export default { '*': '\\u0041' }",
            "export default { '*': '\\0' }",
            "export default { '*': 'a\\\nb' }",
            "export default { '*': 'a\nb' }",
            // Other statements.
            "import x from 'x'\nexport default { '*': 'x' }",
            "import 'x'\nexport default { '*': 'x' }",
            "import type from 'x'\nexport default { '*': 'x' }",
            "import type { Configuration, x } from 'x'\nexport default { '*': 'x' }",
            "import type { Configuration } from 'x' with { type: 'json' }\nexport default { '*': 'x' }",
            "import type { Configuration } from 'x' export default { '*': 'x' }",
            "import type { Configuration } from '\\x'\nexport default { '*': 'x' }",
            "export default { '*': 'x' } satisfies import('\\x').Configuration",
            "'use strict' + x\nmodule.exports = { '*': 'x' }",
            "'use strict' module.exports = { '*': 'x' }",
            "x()\nmodule.exports = { '*': 'x' }",
            "exports = module.exports = { '*': 'x' }",
            "module.exports.x = { '*': 'x' }",
            "module.exports == { '*': 'x' }",
            "exports.default = { '*': 'x' }",
            "export const config = { '*': 'x' }",
            "export { config as default }",
            // Constants.
            "const config = { '*': 'x' } export default config",
            "const config = { '*': 'x' }\nexport default other",
            "const config = { '*': 'x' }\nexport default config.x",
            "const config = { '*': 'x' }\nexport default { '*': 'x' }",
            "const config = { '*': 'x' }\nconfig.x = 'y'\nexport default config",
            "const config = { '*': 'x' }, x = 1\nexport default config",
            "const config = 'x'\nexport default config",
            "const { config } = { '*': 'x' }\nexport default config",
            "const 1 = { '*': 'x' }\nexport default 1",
            "const default = { '*': 'x' }\nexport default default",
            "const let = { '*': 'x' }\nexport default let",
            "const module = { '*': 'x' }\nmodule.exports = module",
            "let config = { '*': 'x' }\nexport default config",
            // Types that say more than a name.
            "const config: { [key: string]: string } = { '*': 'x' }\nexport default config",
            "const config: Record<string, string> = { '*': 'x' }\nexport default config",
            "export default { '*': 'x' } satisfies keyof",
            "export default { '*': 'x' } satisfies const",
            "export default { '*': 'x' } as Config || y",
            "export default { '*': 'x' }\nas Config",
            // Text that does not mean what it looks like.
            "<!-- x\nexport default { '*': 'x' }",
            "// \u{2028}x()\nexport default { '*': 'x' }",
            "\u{feff}export default { '*': 'x' }",
            "#!/usr/bin/env node\nexport default { '*': 'x' }",
            "export default { '*':\u{a0}'x' }",
            "export default { '*': 'x' } satisfies import(\u{a0}'x').Configuration",
            "export default { '*': 'x' } satisfies import('x'\u{a0}).Configuration",
            "export default { \\u0061: 'x' }",
        ] {
            assert!(data(text).is_none(), "{text}");
        }
    }

    #[test]
    fn no_text_is_too_broken_to_read() {
        for text in [
            "'use strict'; import type { A } from 'a'\n\
             const b: import('b').B = { 'c\\'': [`d`, \"e\"], f: { files: 'g' } } as const satisfies H.I\n\
             export default b as J;",
            "module.exports = { a: async (b) => { return ['c', [`d`]]; }, e: f => 'g', h: () => 'i' }",
            "const a = /[b/]\\/c/d, e = 1 / 2 // f\n\
             module.exports = { '*': async (g) => { return `${h[`i`]} j` }, k() {}, 'l': m => m }",
        ] {
            assert!(data(text).is_some() || stays_inside(text), "{text}");
            for at in 0..=text.len() {
                let (start, end) = text.split_at(at);
                for between in ["", "\u{a0}", "é", "😀", "\\", "'", "`", "/", "${", "\r"] {
                    for broken in [
                        format!("{start}{between}{end}"),
                        format!("{start}{between}"),
                    ] {
                        data(&broken);
                        stays_inside(&broken);
                    }
                }
            }
        }
    }

    #[test]
    fn anything_else_needs_node() {
        for text in [
            "",
            // A pattern that starts with `../`.
            "export default { '../*.ts': 'x' }",
            "export default { '*': 'x', \"../*.ts\": 'x' }",
            "export default { '\\x2e./*.ts': 'x' }",
            "export default { ['..' + '/*.ts']: 'x' }",
            "export default { [`../*.ts`]: 'x' }",
            "export default { lint: { files: '../*.ts', fix: 'x' } }",
            "export default { lint: { files: ['*.ts', '../*.ts'], fix: 'x' } }",
            "export default { lint: { files: ['*.ts', ...up], fix: 'x' } }",
            "export default { lint: { 'files': up, fix: 'x' } }",
            "export default { lint: { files, fix: 'x' } }",
            "export default { lint: { '\\x66iles': '../*.ts', fix: 'x' } }",
            "export default { lint: { fix: 'x', ...up } }",
            "export default { lint: { fix: 'x', ['files']: '../*' } }",
            // Rules from somewhere else.
            "export default { ...base, '*': 'x' }",
            "export default { lint }",
            "export default { lint: rule }",
            "export default { lint: make({ files: '../*' }) }",
            "export default { lint: ({ files: '../*' }) }",
            "export default { lint: (() => ({ files: '../*' }))() }",
            "export default { lint: function () { return up }() }",
            "export default { lint: { files: 'x' }.y || up }",
            "export default { get lint() { return up } }",
            "export default base",
            "export default base({ '*': 'x' })",
            "export default { '*': 'x' }.rules",
            "export default { '*': 'x' } && up",
            "export default { '*': 'x' }\n[up]",
            "export default { '*': 'x' } as Config || up",
            "export default ({ '../*.ts': 'x' })",
            "export default (() => up)()",
            "export default [up][0]",
            "export { default } from './base.js'",
            "export * from './base.js'",
            "const up = {}; export { up as default }",
            "module.exports = require('./base')",
            "module.exports = { '*': 'x' }; module.exports['../*'] = 'x'",
            "module.exports = require('./base'); if (x) module.exports = { '*': 'x' }",
            "function f() { exports['../*'] = 'x' } module.exports = { '*': 'x' }",
            "module.exports['../*'] = 'x'",
            "module.exports == { '*': 'x' }",
            "exports.default = { '../*': 'x' }",
            // A constant that something else can change, or that has a pattern.
            "const config = { '../*': 'x' }\nexport default config",
            "const config = { ...up }\nexport default config",
            "const config = { '*': 'x' }\nconfig['../*'] = 'x'\nexport default config",
            "const config = { '*': 'x' }\nfunction f() { `${config}` }\nexport default config",
            "const config = { '*': 'x' }\neval(\"config['../*'] = 'x'\")\nexport default config",
            "const config = { '*': 'x' }.y || up\nexport default config",
            "const config = { '*': 'x' }\n[0] || up\nexport default config",
            "const config = { '*': 'x' } in up ? 1 : up\nexport default config",
            "const config = { '*': 'x' }\nin up ? 1 : up\nexport default config",
            "const config = { '*': 'x' }\ninstanceof up ? 1 : up\nexport default config",
            "const config = { '*': 'x' } satisfies\nX || up\nexport default config",
            "const config = { '*': 'x' }, x = 1\nexport default config",
            "const x = 1, config = { '*': 'x' }\nexport default config",
            "const config = base\nexport default config",
            "let config = { '*': 'x' }\nexport default config",
            "{ const config = { '*': 'x' } }\nexport default config",
            "const config = { '*': 'x' }\nexport default config.x",
            "const config = { '*': 'x' }\nexport default config(up)",
            "const config = { '*': 'x' }\nexport default { ...config, ...up }",
            // The value has another name, which can change it later.
            "const rules = module.exports = {}; rules['../*'] = 'x'",
            "const f = () => module.exports = { '*': 'x' }",
            "export default function lint(files) {}\nlint.then = (done) => done({ '../*': 'x' })",
            // Code after the export can change it.
            "module.exports = { '*': 'x' }\nObject.assign(require(__filename), { '../*': 'x' })",
            "export default (files) => files\nexport const then = (done) => done(up)",
            "export default (files) => { return files }\nexport const then = (done) => done(up)",
            "export default files => files; export function then(done) { done(up) }",
            // The module is a promise.
            "export const then = (done) => done({ default: up })\nexport default { '*': 'x' }",
            "export function then(done) { done({ default: up }) }\nexport default { '*': 'x' }",
            // A promise.
            "export default { then(done) { done({ '../*': 'x' }) } }",
            "export default { 'then': (done) => done({ '../*': 'x' }) }",
            // A module that another tool made.
            "module.exports = { __esModule: 'x', default: { '../*': 'x' } }",
            "module.exports = { default: { '../*': 'x' }, '__esModule': () => 1 }",
            // The prototype has the pattern.
            "export default { lint: { __proto__: up, fix: 'x' } }",
            "export default { lint: { '__proto__': up, fix: 'x' } }",
            // The line ends after a variable.
            "const async = up; export default async\nfunction lint() {}",
            "const async = up; export default async /*\n*/ function lint() {}",
            // `staged` turns these into `../`.
            "export default { '.{.}/*': 'x' }",
            "export default { '{.}./*': 'x' }",
            "export default { lint: { files: '.{./*.ts}', fix: 'x' } }",
            // Quotes and comments that are not what they look like.
            "const x = /'/; export default { '*': up } // '",
            "const x = a / '/; export default {} //'; export default up",
            "const x = a! / '/; export default {} //'; export default up",
            "const x = a.return / '/; export default {} //'; export default up",
            "const x = a[0] / '/; export default {} //'; export default up",
            "const x = (a) / '/; export default {} //'; export default up",
            "const x = {} / '/; export default {} //'; export default up",
            "const x = a++ / '/; export default {} //'; export default up",
            "const x = /a/ / '/; export default {} //'; export default up",
            "const x = `a` / '/; export default {} //'; export default up",
            "const x = 1 / '/; export default {} //'; export default up",
            "const x = a.#return / '/; export default {} //'; export default up",
            "a\n!/'/; export default up //'; export default {}",
            "let x\n/'/; export default up //'; export default {}",
            "import 'a'\n/'/; export default up //'; export default {}",
            "let x: A /*\n*/ /'/; export default up //'; export default {}",
            "x`${/'/}`; export default up //'}`; export default {}",
            "typeof /'/; export default up //'; export default {}",
            "const x = /[/'\"]/, y = /\n/; export default { '*': 'x' }",
            "const x = '\\'; export default { \"*\": \"x\" } //'; export default up",
            "/* export default { '*': 'x' } */ export default up",
            "// \u{2028}export default up\nmodule.exports = { '*': 'x' }",
            "<!-- `\nexport default up // `",
            "export default { '*': `${'}' + '`'}` , ...up }",
            "exp\\u006frt default up",
            "export default { get\u{a0}lint() { return up } }",
            "export default { '*': 'x'",
            "export default { '*': 'x",
        ] {
            assert!(!stays_inside(text), "{text}");
        }
    }

    #[test]
    fn parse_package_type_validates_strictly_in_one_pass() {
        assert_eq!(parse_package_type(br#"{"type":"module"}"#), Ok(Some(true)));
        assert_eq!(
            parse_package_type(br#"{"name":"app","type":"commonjs","scripts":{"a":1}}"#),
            Ok(Some(false))
        );
        assert_eq!(parse_package_type(br#"{"type":"other"}"#), Ok(None));
        assert_eq!(parse_package_type(br#"{"name":"app"}"#), Ok(None));
        // Duplicate non-special keys are allowed, matching Node.js.
        assert_eq!(
            parse_package_type(br#"{"version":"1","version":"2","type":"module"}"#),
            Ok(Some(true))
        );
        // Reject duplicate `type` / `name`, non-string values (including `null`), non-objects,
        // and invalid JSON in other fields.
        for bad in [
            br#"{"type":"module","type":"commonjs"}"#.as_slice(),
            br#"{"name":"a","name":"b"}"#.as_slice(),
            br#"{"type":null}"#.as_slice(),
            br#"{"name":null}"#.as_slice(),
            br#"{"type":123}"#.as_slice(),
            b"[]".as_slice(),
            br#"{"type":"module","broken":[}"#.as_slice(),
            b"{\"type\":\"module\",\"description\":\"bad\xffbyte\"}".as_slice(),
        ] {
            assert_eq!(parse_package_type(bad), Err(()), "{bad:?}");
        }
    }
}
