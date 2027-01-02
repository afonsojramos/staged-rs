#!/usr/bin/env node
'use strict';

// Runs the binary for this machine. It is in an optional dependency and not downloaded by an install
// script, because package managers block these scripts.

const { spawn } = require('node:child_process');
const { accessSync, closeSync, constants, existsSync, openSync, readSync } = require('node:fs');
const os = require('node:os');
const { dirname, join } = require('node:path');

const { version, optionalDependencies } = require('../package.json');

const isWindows = process.platform === 'win32';
const machine = `${isWindows ? 'windows' : process.platform}-${process.arch}`;
const args = process.argv.slice(2);

function fail(message) {
	console.error(`staged: ${message}`);
	process.exit(1);
}

/** The packages that can run here, the best one first. */
function candidates() {
	const name = `staged-rs-${machine}`;
	if (process.platform !== 'linux') {
		return [name];
	}
	const isX64 = process.arch === 'x64';
	const hasGlibcLoader = existsSync(
		isX64 ? '/lib64/ld-linux-x86-64.so.2' : '/lib/ld-linux-aarch64.so.1',
	);
	// Without the standard FHS dynamic linker (Alpine, NixOS without nix-ld, static distroless),
	// the glibc binary cannot execute at all.
	if (!hasGlibcLoader) {
		return [`${name}-musl`];
	}
	const version = readRuntimeGlibcVersion();
	if (version) {
		const [major, minor] = version;
		// The glibc binaries are built on manylinux_2_28 and require glibc >= 2.28.
		return major > 2 || (major === 2 && minor >= 28)
			? [name, `${name}-musl`]
			: [`${name}-musl`];
	}
	const hasMuslLoader = existsSync(`/lib/ld-musl-${isX64 ? 'x86_64' : 'aarch64'}.so.1`);
	return hasMuslLoader ? [`${name}-musl`, name] : [name, `${name}-musl`];
}

function parseGlibcVersion(raw) {
	if (typeof raw !== 'string') {
		return null;
	}
	const match = /^(\d+)\.(\d+)/.exec(raw.trim());
	if (!match) {
		return null;
	}
	return [Number(match[1]), Number(match[2])];
}

function readRuntimeGlibcVersion() {
	try {
		if (!process.report || typeof process.report.getReport !== 'function') {
			return null;
		}
		process.report.excludeNetwork = true;
		return parseGlibcVersion(process.report.getReport()?.header?.glibcVersionRuntime);
	} catch {
		return null;
	}
}

/** The path of the binary in a package. Throws when it cannot run. */
function find(name) {
	let manifest;
	try {
		manifest = require.resolve(`${name}/package.json`);
	} catch {
		throw new Error('not installed');
	}
	// Node.js also looks in the directories above, where another version can be.
	const found = require(manifest);
	if (found.name !== name || found.version !== version) {
		throw new Error(`${dirname(manifest)} has version ${found.version}`);
	}
	const binary = join(dirname(manifest), 'bin', isWindows ? 'staged.exe' : 'staged');
	accessSync(binary, constants.X_OK);
	// The system can run any other file as a shell script, and an empty script succeeds.
	const start = Buffer.alloc(4);
	const file = openSync(binary, 'r');
	readSync(file, start);
	closeSync(file);
	const expected = { linux: '7f454c46', darwin: 'cffaedfe', win32: '4d5a' }[process.platform];
	if (!start.toString('hex').startsWith(expected)) {
		throw new Error(`${binary} is damaged`);
	}
	return binary;
}

const names = candidates();
if (!(names[0] in optionalDependencies)) {
	fail(`npm has no binary for ${machine}. Install one with \`cargo install staged-cli\`.`);
}
let binary;
const problems = [];
for (const name of names) {
	try {
		binary = find(name);
		break;
	} catch (error) {
		problems.push(`\n  ${name}: ${error.message}`);
	}
}
if (!binary) {
	fail(
		`cannot run version ${version} on ${machine}:${problems.join('')}\nInstall the dependencies again on this machine, and do not leave out optional dependencies.`,
	);
}

// Node.js replaces bytes that are not UTF-8 with U+FFFD. Git would then find no index in
// `GIT_INDEX_FILE`, and `staged` no files to check. Names of people do not matter here.
const changed = [
	...args.map((value, index) => [`argument ${index + 1}`, value]),
	...Object.entries(process.env).filter(([key]) => /^GIT_(?!AUTHOR_|COMMITTER_)/.test(key)),
].find(([, value]) => value.includes('\uFFFD'));
if (changed) {
	fail(
		`Node.js cannot pass on ${changed[0]}, because it has bytes that are not UTF-8, or the character U+FFFD. Run this program instead: ${binary}`,
	);
}

if (!isWindows && process.execve) {
	// Signals and the exit code then need no forwarding, and Node.js uses no memory while tasks run.
	// Without the last argument, Node.js 22 passes an empty environment.
	process.execve(binary, [binary, ...args], process.env);
}

const child = spawn(binary, args, { stdio: 'inherit' });
child.on('error', (error) => fail(error.message));
child.on('exit', (code, signal) => {
	if (code !== null) {
		process.exit(code);
	}
	const signalNumber = signal && os.constants.signals[signal];
	process.exit(signalNumber ? 128 + signalNumber : 1);
});
// `staged` still has to put the files in order after a signal, and Git must not go on before that.
for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP', 'SIGBREAK']) {
	process.on(signal, () => {
		// On Windows, the console sends them to both processes, and `kill` would end `staged` at once.
		if (!isWindows) {
			child.kill(signal);
		}
	});
}
