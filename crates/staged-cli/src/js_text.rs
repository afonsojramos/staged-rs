//! What the text of a JavaScript config proves about its rules.
//!
//! To load such a config takes a Node.js process, which costs more time than the rest of the run.
//! When no staged file needs the config, it only matters if a pattern starts with `../`. Most
//! configs are one object with plain keys, so their text shows that there is none. This module only
//! accepts what it understands completely. Node.js loads every other config.

/// Whether the text proves that no pattern of the config starts with `../`: the config is a
/// function, or an object that has all its patterns in the text. When the text is not valid, there
/// are no patterns at all.
///
/// This does not expect another module to change what the config exports, or code before the export
/// to do that later through the module cache.
pub fn stays_inside(text: &str) -> bool {
    // Rare ways to end a line and to start a comment.
    let rare = ["\u{2028}", "\u{2029}", "<!--", "-->"];
    let mut scanner = Scanner {
        text,
        at: 0,
        is_on_new_line: false,
        mentions: 0,
    };
    !rare.iter().any(|rare| text.contains(rare)) && scanner.module().is_some()
}

#[derive(Clone, Copy, PartialEq)]
enum Token<'a> {
    /// A name, a keyword, or a number.
    Word(&'a str),
    /// The text between the quotes.
    String(&'a str),
    Template,
    Arrow,
    Mark(u8),
    End,
}

use Token::{Arrow, End, Mark, String, Template, Word};

/// Reads tokens. Every method returns `None` for text that proves nothing.
struct Scanner<'a> {
    text: &'a str,
    at: usize,
    /// Whether a line ends before the last token.
    is_on_new_line: bool,
    /// How often the text has a word that can change what a module exports.
    mentions: usize,
}

impl<'a> Scanner<'a> {
    /// Everything before the statement that exports the config, and that statement. It has to be the
    /// last one, because code after it could change the config.
    fn module(&mut self) -> Option<()> {
        let mut previous = Mark(b';');
        loop {
            let token = self.next()?;
            match token {
                Word("export") => {
                    // Another export can be the default one too, or make a promise of the module.
                    let is_only = self.next()? == Word("default") && self.mentions == 1;
                    if !is_only {
                        return None;
                    }
                    return self.config();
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
                    return if is_only { self.config() } else { None };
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

    /// An exported value: rules, or a function that gets all files.
    fn config(&mut self) -> Option<()> {
        match self.next()? {
            Mark(b'{') => self.rules()?,
            first => {
                if self.function(first, false)? {
                    return self.rest_of_arrow_function();
                }
            }
        }
        // The value can be a part of something larger, such as `{}.rules`.
        let mut token = self.next()?;
        if matches!(token, Word("as" | "satisfies")) {
            while matches!(token, Word(_) | Mark(b'.')) {
                token = self.next()?;
            }
        }
        if token == Mark(b';') {
            token = self.next()?;
        }
        (token == End).then_some(())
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
                // An object with `then` is a promise, which can stand for anything.
                Word("then" | "__proto__") | String("then" | "__proto__") => return None,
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
            String(_) | Template => {}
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
                // A division, or a regular expression, which can have any quote or bracket.
                (Some(b'/'), _) => return None,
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
                if matches!(word, "module" | "exports" | "export") {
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
                    b'`' => return Some(Template),
                    b'$' if self.byte(0) == Some(b'{') => {
                        self.at += 1;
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
        ] {
            assert!(stays_inside(text), "{text}");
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
}
