// Takes the place of `lib/index.js` in a checkout of lint-staged: the same function, but it runs
// staged. See `fuzz/suite.py`.

import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';

import { translate } from './staged-messages.js';

/** What to pass for each option of lint-staged's Node.js API. */
const FLAGS = {
	all: (on) => [on ? '--all' : '--no-all'],
	allowEmpty: (on) => [on ? '--allow-empty' : '--no-allow-empty'],
	color: (on) => [on ? '--color' : '--no-color'],
	concurrent: (value) => [`--concurrent=${value}`],
	configPath: (value) => ['--config', value],
	continueOnError: (on) => [on ? '--continue-on-error' : '--no-continue-on-error'],
	cwd: (value) => ['--cwd', value],
	debug: (on) => [on ? '--debug' : '--no-debug'],
	diff: (value) => ['--diff', value],
	diffFilter: (value) => ['--diff-filter', value],
	failOnChanges: (on) => [on ? '--fail-on-changes' : '--no-fail-on-changes'],
	hideAll: (on) => [on ? '--hide-all' : '--no-hide-all'],
	hidePartiallyStaged: (on) => [on ? '--hide-partially-staged' : '--no-hide-partially-staged'],
	hideUnstaged: (on) => [on ? '--hide-unstaged' : '--no-hide-unstaged'],
	maxArgLength: (value) => ['--max-arg-length', String(value)],
	quiet: (on) => [on ? '--quiet' : '--no-quiet'],
	relative: (on) => [on ? '--relative' : '--no-relative'],
	revert: (on) => [on ? '--revert' : '--no-revert'],
	stash: (on) => [on ? '--stash' : '--no-stash'],
	verbose: (on) => [on ? '--verbose' : '--no-verbose'],
};

// A function in a config stays in the process of the test, so that it can use what the test
// imported. The config that staged loads calls it from there.
const functions = [];
const server = http.createServer(async (request, response) => {
	let body = '';
	for await (const chunk of request) body += chunk;
	try {
		const result = await functions[Number(request.url.slice(1))](JSON.parse(body));
		response.end(JSON.stringify(result ?? null));
	} catch (error) {
		response.statusCode = 500;
		response.end(String(error));
	}
});
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
server.unref();

/** JavaScript for a config. */
const source = (value) => {
	if (typeof value === 'function') {
		const url = `http://127.0.0.1:${server.address().port}/${functions.push(value) - 1}`;
		return `async (files) => {
			const response = await fetch('${url}', { method: 'POST', body: JSON.stringify(files) });
			if (!response.ok) throw new Error(await response.text());
			return response.json();
		}`;
	}
	if (Array.isArray(value)) return `[${value.map(source).join(',')}]`;
	if (value && typeof value === 'object') {
		const entries = Object.entries(value);
		return `{${entries.map(([key, entry]) => `${JSON.stringify(key)}: ${source(entry)}`).join(',')}}`;
	}
	return JSON.stringify(value);
};

export default async function lintStaged({ config, ...options } = {}, logger = console) {
	const args = Object.entries(options)
		.filter(([name, value]) => value !== undefined && name in FLAGS)
		.flatMap(([name, value]) => FLAGS[name](value));
	// Some tests look for a message that staged only prints with this.
	if (!options.quiet && !options.verbose) args.push('--debug');

	const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'staged-suite-'));
	try {
		if (config) {
			const file = path.join(directory, 'config.mjs');
			await fs.writeFile(file, `export default ${source(config)}`);
			args.push('--config', file);
		}
		const child = spawn(process.env.STAGED_BIN, args, {
			cwd: options.cwd,
			stdio: ['ignore', 'pipe', 'pipe'],
		});
		let output = '';
		child.stdout.on('data', (chunk) => (output += chunk));
		child.stderr.on('data', (chunk) => (output += chunk));
		const code = await new Promise((resolve, reject) => {
			child.on('close', resolve);
			child.on('error', reject);
		});
		if (output) logger.log(translate(output));
		return code === 0;
	} finally {
		await fs.rm(directory, { recursive: true, force: true });
	}
}
