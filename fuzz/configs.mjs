// Writes random JavaScript configs, and compares what staged reads from them with what Node.js loads.
// `configs.py` runs it:
//
//	node --experimental-vm-modules configs.mjs <reader> <seed> <directory>
//
// It prints the number of configs of which staged knew the rules, and the number of proofs, and then
// what is wrong.

import { spawnSync } from 'node:child_process';
import { mkdirSync, symlinkSync, writeFileSync } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import vm from 'node:vm';

const COUNT = 2000;
const [reader, firstSeed, directory] = process.argv.slice(2);

let state = Number(firstSeed);
function random() {
	state = (state + 0x6d2b79f5) | 0;
	let mixed = Math.imul(state ^ (state >>> 15), 1 | state);
	mixed = (mixed + Math.imul(mixed ^ (mixed >>> 7), 61 | mixed)) ^ mixed;
	return ((mixed ^ (mixed >>> 14)) >>> 0) / 2 ** 32;
}
const chance = (probability) => random() < probability;
const below = (limit) => Math.floor(random() * limit);
const pick = (list) => list[below(list.length)];
const usually = (value, others) => (chance(0.8) ? value : pick(others));
const several = (limit, make) => Array.from({ length: below(limit) }, make);

function mutate(text, pieces, limit) {
	for (let left = below(limit); left > 0; left--) {
		const at = below(text.length + 1);
		const kind = random();
		if (kind < 0.5) {
			text = text.slice(0, at) + pick(pieces) + text.slice(at);
		} else if (kind < 0.8) {
			text = text.slice(0, at) + text.slice(at + 1 + below(5));
		} else {
			const from = below(text.length);
			text = text.slice(0, at) + text.slice(from, from + 12) + text.slice(at);
		}
	}
	return text;
}

// Configs that are only data, most of them valid.

const space = () =>
	pick(['', '', ' ', ' ', '\n', '\n  ', '\t', " /* it's */ ", ' // "\n', '\r\n', '/**/']);
const CHARACTERS = ['a', 'b', ' ', '*', '.', '{', '}', ',', '-', '--fix', "\\'", '\\"', '\\\\'];
CHARACTERS.push('\\n', '\\d', '\\.', 'é', '/', '//', '/*', '$', '!', '\\`', '\t', '\\/', '\\é');
function string() {
	const quote = pick(["'", "'", '"', '`']);
	return quote + several(5, () => pick(CHARACTERS)).join('') + quote;
}

const KEYS = ["'*.ts'", '"*"', "'../*'", 'lint', 'a$', '_', 'default', 'get', 'async', "''", 'if'];
KEYS.push('then', "'then'", '__proto__', "'__proto__'", '__esModule', '1', "'1'", '01', '1e3');
KEYS.push("'-1'", 'files', 'fix', 'constructor', 'toString', 'hasOwnProperty');
const key = () => {
	if (chance(0.6)) return string();
	return chance(0.1) ? String(below(3)) : pick(KEYS);
};

const CODE = ['true', 'false', 'null', 'undefined', '0', '1n', '(1)', "('x')", '/x/', "'a' + 'b'"];
CODE.push('`a${1}b`', '[,]', "['a',,'b']", "'a'.b", 'files');

const list = (items) =>
	`[${space()}${items.join(`${space()},${space()}`)}${items.length && chance(0.2) ? ',' : ''}${space()}]`;

function object(depth) {
	const entry = () => `${key()}${space()}:${space()}${value(depth + 1)}`;
	const entries = several(4, entry);
	const end = entries.length && chance(0.3) ? ',' : '';
	return `{${space()}${entries.join(`${space()},${space()}`)}${end}${space()}}`;
}

const namedRule = () =>
	`{ files: ${chance(0.9) ? string() : constantFunction(2)}, ${pick(['fix', 'check', 'inputs'])}: ${value(2)} }`;

function value(depth) {
	const kind = random();
	if (chance(0.25)) return constantFunction(depth);
	if (depth === 1 && chance(0.15)) return namedRule();
	if (kind < 0.6 || depth > 3) return string();
	if (kind < 0.8) return list(several(4, () => value(depth + 1)));
	if (kind < 0.93) return object(depth);
	return chance(0.7) ? string() : pick(CODE);
}

const PARAMETERS = ['(files)', 'files', '_', '(files, other)', '(...files)', '({ files })'];
PARAMETERS.push('(a = 1)', '(default)', 'await', '(eval)', '(files,)', 'async', '(files: string)');
function constantFunction(depth) {
	const returned = (depth) => {
		if (chance(0.6) || depth > 3) return chance(0.85) ? string() : pick([...CODE, "''", "' '"]);
		return list(several(4, () => returned(depth + 1)));
	};
	const start = usually('', ['async ', 'async\n', 'async/**/']) + usually('()', PARAMETERS);
	const arrow = `${start}${usually(' ', ['', '\n', '/*\n*/'])}=>${space()}`;
	if (chance(0.65)) return arrow + returned(depth);
	const before = usually('', ["'use strict';", 'x;', 'if (1) ']);
	const after = usually(pick([';', '']), [';;', '; 1', ', 2', '.x', '\n1']);
	const between = usually(' ', ['', '\n', '/*\n*/', '/**/']);
	return `${arrow}{${space()}${before}return${between}${returned(depth)}${space()}${after}${space()}}`;
}

const TYPES = ['Record<string, string>', 'const', 'any', 'keyof', 'typeof x', '{ [a: string]: b }'];
TYPES.push('A.b', 'A\n.B', 'A[]', 'A | B', "import('\\x').A", "import(\u00a0'x').A");
const type = () =>
	usually(pick(['Configuration', 'A.B', "import('lint-staged').Configuration"]), TYPES);
const cast = () =>
	chance(0.85) ? '' : ` ${pick(['as', 'satisfies', 'as const satisfies'])}${pick([' ', '\n'])}${type()}`;
const end = () => usually(pick([';', '\n', ';\n']), ['', ' ', '/*\n*/', ';;', ' // x\n', ',']);
const IMPORTED = ['{ Configuration }', '{Configuration, A}', '{ A as B }', 'A', '* as A', '{}'];
IMPORTED.push('{ type A }', 'A, { B }', 'type', 'from', '{ Configuration, }');
const typeImport = () =>
	`import type ${pick(IMPORTED)} from ${usually("'lint-staged'", ['"x"', "'\\x'"])}${end()}`;

const NAMES = ['a$', '_', 'Configuration', 'A', 'module', 'exports', 'require', 'let', 'static'];
NAMES.push('await', 'yield', 'async', 'of', 'as', 'eval', 'arguments', 'undefined', 'NaN', 'type');
NAMES.push('class', 'public', 'from', 'get', '__dirname', 'satisfies');
const STARTS = ['\n', '// @ts-check\n', '/** @type {import("x").Y} */\n', '#!/usr/bin/env node\n'];
STARTS.push('\ufeff', '<!-- x\n', '// \u2028');
const EXPORTS = ['module.exports=', 'exports.default =', 'module\n.exports\n='];
EXPORTS.push('module.exports = exports =');
const DIRECTIVES = ["'use strict'", '"use strict"', "'use asm'", "('use strict')"];

function dataConfig() {
	const exported = (what) =>
		`${usually(pick(['export default', 'module.exports =']), EXPORTS)}${pick([' ', '\n', '/**/'])}${what}${cast()}${end()}`;
	const directive = chance(0.8) ? '' : pick(DIRECTIVES) + end();
	const imports = several(chance(0.8) ? 1 : 3, typeImport).join('');
	const start = usually('', STARTS) + directive + imports;
	if (chance(0.5)) return start + exported(object(0));
	const name = usually('config', NAMES);
	const annotation = chance(0.7) ? '' : `${space()}:${space()}${type()}`;
	const constant = `${usually('const', ['let', 'var'])} ${name}${annotation}`;
	const other = chance(0.95) ? name : pick(NAMES);
	return `${start}${constant}${space()}=${space()}${object(0)}${cast()}${end()}${exported(other)}`;
}

const DATA_PIECES = ["'", '"', '`', '/', '/*', '*/', '//', '\n', '\r', '\\', '{', '}', '(', ')'];
DATA_PIECES.push('[', ']', ',', ':', ';', '=', '=>', '.', '...', '${', '+', '1', ' as X', ' in ');
DATA_PIECES.push(' satisfies X', 'export ', 'default ', 'const ', 'type ', 'import ', 'x', ' ');
DATA_PIECES.push('!', '?', '\u2028', '\u00a0', '\\u0061', '\\x61', '\\0', '\\8', 'async ', 'get ');
DATA_PIECES.push('new ', 'await ', '-->', '<!--', '#', '() => ', 'return ', '{ return ', ' }', '\0');

// What Node.js does with a package that has this manifest.
const MANIFESTS = {
	none: '{ "name": "x" }',
	module: '{ "type": "module" }',
	commonjs: '{ "type": "commonjs" }',
	unknown: '{ "type": "Module" }',
	number: '{ "type": 1 }',
	null: '{ "type": null }',
	name: '{ "name": 1, "type": "module" }',
	main: '{ "main": 1, "type": "module" }',
	exports: '{ "exports": 1, "type": "module" }',
	twice: '{ "type": "commonjs", "type": "module" }',
	unknownLast: '{ "type": "module", "type": "x" }',
	numberFirst: '{ "name": 1, "name": "x", "type": "module" }',
	escaped: '{ "typ\\u0065": "module" }',
	deep: '{ "a": { "type": "commonjs" }, "type": "module" }',
	list: '["module"]',
	empty: '',
	comma: '{ "type": "module", }',
	more: '{ "type": "module" } }',
	mark: '\ufeff{ "type": "module" }',
	'node_modules/package': '{ "type": "module" }',
	node_modules: null,
};
const PACKAGES = [...Array(20).fill('none'), ...Array(10).fill('module')];
PACKAGES.push(...Array(10).fill('commonjs'), ...Object.keys(MANIFESTS));

// Configs with code. `up` and `files` are patterns that start with `../`.

const PROGRAMS = [
	"export const then = (done) => done({ default: up })\nexport default { '*': 'x' }",
	"module.exports = { '*': 'x' }\nObject.assign(require(__filename), up)",
	"const rules = module.exports = {}; rules['../*'] = 'x'",
	"export default { then(done) { done({ '../*': 'x' }) } }",
	"const async = up;\nexport default async\nfunction helper() {}",
	"export default async function (f) { return '../*' }\nconst x = 1",
	"export default { lint: { __proto__: up, check: 'x' } }",
	"export default { lint: { check: 'x', files: '*', a: up } }",
	"export default function lint(f) {}\nlint.then = (done) => done({ '../*': 'x' })",
	"export default { '.{.}/*.ts': 'x' }",
	"export default { lint: { files: ['.{./*.ts}', 'a{b}'], fix: 'x' } }",
	"module.exports = { '*.ts': 'x', lint: { files: '*.ts', fix: 'y' } };",
	"export default { '*': (f) => { return [`${f}`] }, 'a': async f => f };",
	"export default { ...up, '*': 'x' }",
	"module.exports = up; if (ok) module.exports = { '*': 'x' }",
	"export default { lint: { files: ['*.ts', '../*.md'], check: () => 1 } }",
	"export default { '*': 'x' /* it's */, // \" `\n '../*': 'y' }",
	"const s = `'${up['../*.ts']}'`; export default { [`../*`]: s, 'b'(f) { return f } }",
	"export default { a: function (f) { return f }, get b() { return { files: '../x', fix: 'a' } } }",
	"const config = { '*.ts': 'x' };\nexport default config;",
	"const config = { '*': (f) => f, lint: { files: '*.md', fix: 'x' } }\nmodule.exports = config",
	"const config = { '*': 'x' }\nconfig['../*'] = 'y'\nexport default config",
	"const config = { '*': 'x' }\nfunction f() { config['../*'] = 1 }\nf()\nexport default config",
	"const config = { '*': 'x' }\neval(\"config['../*'] = 'x'\")\nexport default config",
	"const config = { '*': 'x' }.y || up\nexport default config",
	"const a = 4 / b / 2, re = /['\"/]/g\nexport default { '*': (f) => f.filter((f) => !/x'/.test(f)) }",
	"const x = b / '/; export default {} //'; export default up",
	"const x = /'/; export default up //'; export default {}",
	"const x = b.return / '/; export default {} //'; export default up",
	"const x = b++ / '/; export default {} //'; export default up",
	"const x = [b][0] / '/; export default {} //'; export default up",
	"const x = [/[/]'/]; export default up //'; export default {}",
	"typeof /'/; export default up //'; export default {}",
	"a\n!/'/; export default up //'; export default {}",
	"let x\n/'/; export default up //'; export default {}",
	"String.raw`${/'/}`; export default up //'}`; export default {}",
	"const config = { '*': 'x' }\nin up ? 1 : up\nexport default config",
	"const x = 1; module.exports = { '*': (f) => { return /[`/]/.test(f) ? up : 'x' } }",
];
const PROGRAM_PIECES = [...DATA_PIECES, "'../*'", '`../*`', '"\\x2e./*"', "['../*']: 'z'", '../*'];
PROGRAM_PIECES.push('up', 'up,', '.up', '= up', '? up :', 'config', 'config = up;', 'lint', 'rules');
PROGRAM_PIECES.push("config['../*'] = 'x';", 'const config = ', 'eval(', 'then', 'then: ', 'async\n');
PROGRAM_PIECES.push('__proto__: ', '{.}', '{./', "files: '../*'", ' files', 'done(up)', 'module');
PROGRAM_PIECES.push('exports', 'module.exports = ', 'export default ', 'export { up as default }');
PROGRAM_PIECES.push('require(__filename)', 'Object.assign(', 'function ', 'if (ok) ', 'else ', '||');
PROGRAM_PIECES.push('&&', "/['\"]/", '/x/g', "/'/", "/ '/", '/[/]/', 'return /', 'a.return / ', '!/');
PROGRAM_PIECES.push('b++ / ', '`a` / ', ') / ', '} / ', '= /', ', /', '\nin up', ' in up', '[0]');

// How Node.js loads them.

const wait = (value, time) => {
	let timer;
	const late = new Promise((_, reject) => {
		timer = setTimeout(reject, time, new Error('too late'));
	});
	return Promise.race([value, late]).finally(() => clearTimeout(timer));
};

const isObject = (value) => typeof value === 'object' && value !== null && !Array.isArray(value);

/**
 * Commands inside this many lists. A command that a function returns gets no files, which staged
 * writes as `\\0`. It leaves a function to Node.js when that returns nothing, or something wrong.
 */
async function commands(value, lists = 0) {
	if (Array.isArray(value)) {
		return Promise.all(Array.from(value, (one) => commands(one, lists + 1)));
	}
	if (typeof value !== 'function') return data(value);
	const mark = (returned, lists) => {
		if (Array.isArray(returned) && returned.length > 0 && lists < 2) {
			return returned.map((one) => mark(one, lists + 1));
		}
		if (typeof returned === 'string' && returned.trim()) return `\0${returned}`;
		throw new Error('a function returns no commands');
	};
	return mark(await wait(value(['/a b/c.ts', '/d.ts']), 20), lists);
}

/** A value that has no code. */
function data(value, depth = 0) {
	if (typeof value === 'function' || depth > 9) throw new Error('this is no data');
	if (typeof value === 'string' && value.includes('\0')) throw new Error('this is a mark');
	if (Array.isArray(value)) return Array.from(value, (one) => data(one, depth + 1));
	if (!isObject(value)) return value;
	return Object.fromEntries(Object.entries(value).map(([key, one]) => [key, data(one, depth + 1)]));
}

/** What a config means for staged. */
async function meaning(config) {
	const entries = Object.entries(config).map(async ([key, rule]) => {
		if (!isObject(rule)) return [key, await commands(rule)];
		const options = Object.entries(rule).map(async ([option, value]) => [
			option,
			['fix', 'check'].includes(option) ? await commands(value) : data(value),
		]);
		return [key, Object.fromEntries(await Promise.all(options))];
	});
	return Object.fromEntries(await Promise.all(entries));
}

/** Loads a file like the bridge of staged. */
async function load(file) {
	const loaded = await wait(import(pathToFileURL(file).href), 2000);
	let config = loaded.default;
	if (config?.__esModule && Object.hasOwn(config, 'default')) config = config.default;
	return wait(config, 20);
}

/** The value of a program. It gets its own global object, because it can do anything to it. */
async function run(text) {
	const names = { up: { '../*.ts': 'x', files: '../x', fix: 'y' }, files: '../*.ts' };
	const context = vm.createContext({ ...names, ok: true, a: { '../q': 1 }, b: 1, f: 1, X: 1 });
	if (!/\bexport\b/.test(text)) {
		const module = { exports: {} };
		const wrapped = `(function (module, exports, require, __filename) {${text}\n})`;
		const main = vm.runInContext(wrapped, context, { timeout: 50 });
		main(module, module.exports, () => module.exports, 'x');
		return wait(module.exports, 20);
	}
	const script = / (as|satisfies) /.test(text) ? stripTypeScriptTypes(text) : text;
	const module = new vm.SourceTextModule(script, { context });
	await module.link(() => {
		throw new Error('there is no other module');
	});
	await wait(module.evaluate({ timeout: 50 }), 200);
	const namespace = await wait(Promise.resolve(module.namespace), 20);
	return wait(namespace.default, 20);
}

/** The patterns of a config, after lint-staged and staged repair wrong braces. */
function patterns(config) {
	if (!isObject(config)) return [];
	const all = Object.entries(config).flatMap(([key, rule]) =>
		isObject(rule) && 'files' in rule ? [key, rule.files].flat() : [key],
	);
	return all.filter((one) => typeof one === 'string').map((one) => one.replace(/[{}]/g, ''));
}

// Something always waits, so that Node.js does not end when a config waits forever.
setInterval(() => {}, 1000);
const print = process.stdout.write.bind(process.stdout);
const exit = process.exit.bind(process);
process.on('unhandledRejection', () => {});
process.on('uncaughtException', () => {});
process.removeAllListeners('warning');
process.on('warning', () => {});

for (const [name, manifest] of Object.entries(MANIFESTS)) {
	mkdirSync(path.join(directory, name), { recursive: true });
	if (manifest !== null) writeFileSync(path.join(directory, name, 'package.json'), manifest);
}
const ENDINGS = ['js', 'js', 'js', 'mjs', 'cjs', 'ts', 'ts', 'mts', 'cts'];
const configs = Array.from({ length: COUNT }, (_, index) => {
	const isProgram = index % 2 === 0;
	const text = isProgram
		? mutate(pick(PROGRAMS), PROGRAM_PIECES, 4)
		: mutate(dataConfig(), DATA_PIECES, chance(0.6) ? 1 : 3);
	const file = path.join(directory, pick(PACKAGES), `${index}.${pick(ENDINGS)}`);
	if (chance(0.05)) {
		const target = path.join(directory, pick(PACKAGES), `${index}.linked.${pick(ENDINGS)}`);
		writeFileSync(target, text);
		symlinkSync(target, file);
	} else {
		writeFileSync(file, text);
	}
	return { isProgram, text, file };
});
const read = spawnSync(reader, { input: configs.map(({ file }) => `${file}\n`).join('') });
if (read.status !== 0) {
	print(`the reader failed: ${read.stderr}`);
	exit(1);
}
const answers = read.stdout.toString().split('\n');

let known = 0;
let proven = 0;
const problems = [];
async function check(index) {
	const { isProgram, text, file } = configs[index];
	const staysInside = answers[index][0] === '1';
	const json = answers[index].slice(1);
	// These can run for a long time.
	if ((!json && !staysInside) || /\b(for|while)\b/.test(text)) return;
	let config;
	let error;
	try {
		config = isProgram && !json ? await run(text) : await load(file);
	} catch (reason) {
		error = reason;
	}
	const about = `${path.relative(directory, file)}: ${JSON.stringify(text)}`;
	if (staysInside && !error) {
		proven++;
		const outside = patterns(config).filter((pattern) => pattern.startsWith('../'));
		if (outside.length > 0) problems.push(`${about}\n  staged does not expect ${outside}`);
	}
	if (json) {
		known++;
		const rules = JSON.parse(json);
		const ours = JSON.stringify(rules);
		let theirs;
		try {
			if (error) throw error;
			theirs = JSON.stringify(await meaning(config));
		} catch (reason) {
			theirs = `an error: ${reason.message}`;
		}
		if (ours !== theirs) problems.push(`${about}\n  staged reads ${ours}\n  Node.js loads ${theirs}`);
		// JavaScript puts these first, also in the line above. The order of the rules would be another.
		if (Object.keys(rules).some((key) => /^\d+$/.test(key))) problems.push(`${about}\n  has numbers`);
	}
}

for (const index of configs.keys()) {
	try {
		await check(index);
	} catch (error) {
		problems.push(`${configs[index].file}: ${JSON.stringify(configs[index].text)}\n  ${error.stack}`);
	}
}
print(`${known} ${proven}\n${problems.join('\n')}`);
exit(0);
