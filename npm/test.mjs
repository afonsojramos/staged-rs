// Installs the packages from a registry on this machine and makes commits with them.
//
// Usage: node npm/test.mjs <binary> [npm | pnpm | yarn | yarn-pnp | bun]
//
// `<binary>` is `staged` for this machine. The other machines get an empty file.

import assert from 'node:assert/strict';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import {
	chmodSync,
	cpSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	readdirSync,
	realpathSync,
	rmSync,
	writeFileSync,
} from 'node:fs';
import { createServer } from 'node:http';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

import { DIST, TARGETS, VERSION, binaryName, build } from './build.mjs';

const [binary, manager = 'npm'] = process.argv.slice(2);
const isYarnPnp = manager === 'yarn-pnp';
const isMusl =
	process.platform === 'linux' && !process.report?.getReport?.()?.header?.glibcVersionRuntime;
const isWindows = process.platform === 'win32';
const system = isWindows ? 'windows' : process.platform;
const machine = `${system}-${process.arch}${isMusl ? '-musl' : ''}`;
const LAUNCHER = join('node_modules', 'staged-rs', 'bin', 'staged.js');
const base = mkdtempSync(join(tmpdir(), 'staged-npm-'));

const env = {
	...process.env,
	GIT_CONFIG_GLOBAL: join(base, 'gitconfig'),
	GIT_CONFIG_SYSTEM: join(base, 'gitconfig'),
	NPM_CONFIG_USERCONFIG: join(base, 'npmrc'),
	NPM_CONFIG_CACHE: join(base, 'cache'),
	// Not an argument, because a shell would split a path with spaces.
	NPM_CONFIG_PACK_DESTINATION: base,
	YARN_CACHE_FOLDER: join(base, 'yarn-cache'),
	YARN_ENABLE_GLOBAL_CACHE: 'false',
	YARN_ENABLE_IMMUTABLE_INSTALLS: 'false',
	pnpm_config_store_dir: join(base, 'pnpm-store'),
	BUN_INSTALL_CACHE_DIR: join(base, 'bun-cache'),
};

/** Package managers are scripts, which Windows only starts in a shell. */
async function manage(program, args, cwd) {
	const stdio = ['ignore', 'ignore', 'inherit'];
	const [code] = await once(spawn(program, args, { cwd, env, shell: isWindows, stdio }), 'exit');
	assert.equal(code, 0, `${program} ${args.join(' ')}`);
}

async function pack() {
	const binaries = join(base, 'binaries');
	for (const { target } of TARGETS) {
		const file = join(binaries, target, binaryName(target));
		mkdirSync(join(binaries, target), { recursive: true });
		if (target === machine) {
			cpSync(binary, file);
			// As after a download from GitHub Actions.
			chmodSync(file, 0o644);
		} else {
			writeFileSync(file, '');
		}
	}
	build(binaries);
	const packages = new Map();
	for (const name of readdirSync(DIST)) {
		await manage('npm', ['pack', '--silent'], join(DIST, name));
		const archive = readFileSync(join(base, `${name}-${VERSION}.tgz`));
		packages.set(name, {
			archive,
			manifest: JSON.parse(readFileSync(join(DIST, name, 'package.json'), 'utf8')),
		});
	}
	return packages;
}

async function serve(packages) {
	const server = createServer((request, response) => {
		const [, name, file] = request.url.split('/');
		const found = packages.get(name);
		if (!found) {
			response.writeHead(404).end('{}');
		} else if (file) {
			response.end(found.archive);
		} else {
			const integrity = createHash('sha512').update(found.archive).digest('base64');
			const tarball = `${registry}/${name}/${name}-${VERSION}.tgz`;
			const dist = { tarball, integrity: `sha512-${integrity}` };
			response.setHeader('content-type', 'application/json');
			response.end(
				JSON.stringify({
					name,
					'dist-tags': { latest: VERSION },
					versions: { [VERSION]: { ...found.manifest, dist } },
					// Some package managers refuse versions that are new.
					time: { [VERSION]: '2026-01-01T00:00:00.000Z' },
				}),
			);
		}
	});
	server.listen(0, '127.0.0.1');
	await once(server, 'listening');
	const registry = `http://127.0.0.1:${server.address().port}`;
	return { registry, server };
}

function git(cwd, ...args) {
	return spawnSync('git', args, { cwd, env, encoding: 'utf8' });
}

async function project(registry) {
	const cwd = join(base, 'project');
	mkdirSync(cwd);
	writeFileSync(join(cwd, 'package.json'), '{ "name": "project", "private": true }\n');
	if (isYarnPnp) {
		writeFileSync(join(cwd, 'yarn.lock'), '');
		writeFileSync(
			join(cwd, '.yarnrc.yml'),
			`nodeLinker: pnp\nnpmRegistryServer: "${registry}"\nunsafeHttpWhitelist:\n  - 127.0.0.1\nenableGlobalCache: false\ncacheFolder: "./.yarn/cache"\nenableTelemetry: false\n`,
		);
		writeFileSync(join(cwd, '.gitignore'), '.yarn\n.pnp.*\n');
	} else {
		writeFileSync(join(cwd, '.npmrc'), `registry=${registry}\n`);
		writeFileSync(join(cwd, '.gitignore'), 'node_modules\n');
	}
	writeFileSync(
		join(cwd, 'task.cjs'),
		`const fs = require('node:fs');
for (const file of process.argv.slice(2)) {
	const text = fs.readFileSync(file, 'utf8');
	if (text.includes('fail')) process.exit(1);
	fs.writeFileSync(file, text.toUpperCase());
	if (text.includes('wait')) setTimeout(() => {}, 60_000);
}
`,
	);
	writeFileSync(join(cwd, '.lintstagedrc.json'), '{ "*.txt": "node task.cjs" }\n');
	const pmCommand = isYarnPnp ? 'yarn' : manager;
	await manage(pmCommand, [pmCommand === 'npm' ? 'install' : 'add', '-D', 'staged-rs'], cwd);

	writeFileSync(env.GIT_CONFIG_GLOBAL, '[user]\n\tname = test\n\temail = test@example.com\n');
	git(cwd, 'init', '-q');
	const hook = join(cwd, '.git/hooks/pre-commit');
	writeFileSync(
		hook,
		isYarnPnp ? '#!/bin/sh\nexec yarn staged\n' : '#!/bin/sh\nexec node_modules/.bin/staged\n',
	);
	chmodSync(hook, 0o755);
	return cwd;
}

function change(cwd, text) {
	writeFileSync(join(cwd, 'a.txt'), text);
	git(cwd, 'add', 'a.txt');
}

/**
 * Send `signal` while a task runs, to the launcher like `kill`, or to its group like a terminal.
 * `staged` has to undo the task before the launcher ends.
 */
async function interrupt(cwd, signal, isForGroup, options) {
	change(cwd, 'wait');
	const child = spawn(process.execPath, [LAUNCHER], {
		cwd,
		env: { ...env, NODE_OPTIONS: options },
		stdio: 'ignore',
		detached: true,
	});
	const limit = AbortSignal.timeout(30_000);
	const ended = once(child, 'exit', { signal: limit });
	try {
		while (readFileSync(join(cwd, 'a.txt'), 'utf8') !== 'WAIT') {
			await Promise.race([sleep(10), ended]);
			assert.deepEqual([child.exitCode, child.signalCode], [null, null]);
		}
		process.kill(isForGroup ? -child.pid : child.pid, signal);
		assert.deepEqual(await ended, [130, null]);
	} finally {
		try {
			process.kill(-child.pid, 'SIGKILL');
		} catch {
			// All of them ended.
		}
	}
	assert.equal(readFileSync(join(cwd, 'a.txt'), 'utf8'), 'wait');
}

/** The launcher has to stop when it cannot start the right binary in the right way. */
function refuses(cwd, message, program = process.execPath, args = [LAUNCHER]) {
	const { status, stderr } = spawnSync(program, args, { cwd, env, encoding: 'utf8' });
	assert.equal(status, 1, stderr);
	assert.match(stderr, message);
}

function checkRefusals(cwd) {
	const launcher = realpathSync(join(cwd, LAUNCHER));
	const manifest = createRequire(launcher).resolve(`staged-rs-${machine}/package.json`);
	const program = join(manifest, '../bin', binaryName(machine));
	if (!isWindows) {
		// Only a shell can set such a path.
		const script = `GIT_INDEX_FILE="$(printf '/\\377')" exec "$0" "$1"`;
		refuses(cwd, /cannot pass on GIT_INDEX_FILE/, 'sh', ['-c', script, process.execPath, LAUNCHER]);
		chmodSync(program, 0o644);
		refuses(cwd, /EACCES/);
		chmodSync(program, 0o755);
	}
	const content = readFileSync(program);
	writeFileSync(program, '');
	refuses(cwd, /is damaged/);

	// Node.js also finds packages in the directories above.
	const above = join(base, 'node_modules', `staged-rs-${machine}`);
	cpSync(join(manifest, '..'), above, { recursive: true });
	writeFileSync(join(above, 'bin', binaryName(machine)), content);
	rmSync(program);
	refuses(cwd, /ENOENT/);
	const text = readFileSync(manifest, 'utf8');
	writeFileSync(
		join(above, 'package.json'),
		text.replace(`"version": "${VERSION}"`, '"version": "0.0.1"'),
	);
	rmSync(join(manifest, '..'), { recursive: true });
	refuses(cwd, /has version 0\.0\.1/);
	rmSync(above, { recursive: true });
	refuses(cwd, new RegExp(`staged-rs-${machine}: not installed`));
}

function checkLinuxFallbackSelection(cwd) {
	const launcherPath = realpathSync(join(cwd, LAUNCHER));
	const { selectCandidates } = createRequire(launcherPath)(launcherPath);

	assert.deepEqual(
		selectCandidates({
			platform: 'linux',
			arch: 'x64',
			hasFile: (p) => p === '/lib64/ld-linux-x86-64.so.2',
			glibcVersion: [2, 38],
		}),
		{ names: ['staged-rs-linux-x64', 'staged-rs-linux-x64-musl'], fallbackHint: null },
	);

	const oldGlibc = selectCandidates({
		platform: 'linux',
		arch: 'x64',
		hasFile: (p) => p === '/lib64/ld-linux-x86-64.so.2',
		glibcVersion: [2, 27],
	});
	assert.deepEqual(oldGlibc.names, ['staged-rs-linux-x64-musl']);
	assert.match(oldGlibc.fallbackHint, /glibc >= 2\.28 \(found 2\.27\)/);
	assert.match(oldGlibc.fallbackHint, /npm install --libc=musl staged-rs/);
	assert.match(oldGlibc.fallbackHint, /pnpm add --libc=musl -D staged-rs/);

	const missingLoader = selectCandidates({
		platform: 'linux',
		arch: 'arm64',
		hasFile: () => false,
		glibcVersion: [2, 38],
	});
	assert.deepEqual(missingLoader.names, ['staged-rs-linux-arm64-musl']);
	assert.match(missingLoader.fallbackHint, /\/lib\/ld-linux-aarch64\.so\.1/);
	assert.match(missingLoader.fallbackHint, /npm install --libc=musl staged-rs/);
	assert.match(missingLoader.fallbackHint, /pnpm add --libc=musl -D staged-rs/);
	assert.match(missingLoader.fallbackHint, /nix-ld/);

	assert.deepEqual(
		selectCandidates({
			platform: 'linux',
			arch: 'x64',
			hasFile: (p) => p === '/lib64/ld-linux-x86-64.so.2' || p === '/lib/ld-musl-x86_64.so.1',
			glibcVersion: null,
		}),
		{ names: ['staged-rs-linux-x64-musl', 'staged-rs-linux-x64'], fallbackHint: null },
	);

	// On Linux glibc hosts where only the glibc package was installed, simulate glibc < 2.28 and
	// verify the real launcher prints the actionable `--libc=musl` remediation instead of generic text.
	if (process.platform === 'linux' && !isMusl) {
		const mockOldGlibc =
			"Object.defineProperty(process, 'report', { value: { excludeNetwork: true, getReport: () => ({ header: { glibcVersionRuntime: '2.27' } }) }, configurable: true });";
		const res = spawnSync(
			process.execPath,
			['--import', `data:text/javascript,${encodeURIComponent(mockOldGlibc)}`, LAUNCHER, '--version'],
			{ cwd, env, encoding: 'utf8' },
		);
		assert.equal(res.status, 1, res.stderr);
		assert.match(res.stderr, /staged-rs-linux-.*-musl: not installed/);
		assert.match(res.stderr, /npm install --libc=musl staged-rs/);
	}
}

async function checkLinuxMuslOverrideInstall(registry, pkgManager) {
	const muslCwd = join(base, `project-musl-${pkgManager}`);
	mkdirSync(muslCwd);
	writeFileSync(join(muslCwd, '.npmrc'), `registry=${registry}\n`);
	writeFileSync(
		join(muslCwd, 'package.json'),
		`{ "name": "project-musl-${pkgManager}", "private": true }\n`,
	);
	const args =
		pkgManager === 'npm'
			? ['install', '--libc=musl', '-D', 'staged-rs']
			: ['add', '--libc=musl', '-D', 'staged-rs'];
	await manage(pkgManager, args, muslCwd);
	const muslPkg = `staged-rs-linux-${process.arch}-musl`;
	if (pkgManager === 'npm') {
		const installed = readdirSync(join(muslCwd, 'node_modules')).filter(
			(name) => !name.startsWith('.'),
		);
		assert.deepEqual(installed, ['staged-rs', muslPkg]);
	} else {
		const launcherPath = realpathSync(join(muslCwd, LAUNCHER));
		const resolved = createRequire(launcherPath).resolve(`${muslPkg}/package.json`);
		assert.ok(resolved.endsWith(`${muslPkg}/package.json`), `expected ${muslPkg}, got ${resolved}`);
		assert.throws(
			() => createRequire(launcherPath).resolve(`staged-rs-linux-${process.arch}/package.json`),
			'glibc package must not be installed when --libc=musl is requested',
		);
	}
}

const { registry, server } = await serve(await pack());
try {
	const cwd = await project(registry);

	if (manager === 'npm') {
		const installed = readdirSync(join(cwd, 'node_modules')).filter((name) => !name.startsWith('.'));
		assert.deepEqual(installed, ['staged-rs', `staged-rs-${machine}`]);
		const bundledSchema = readFileSync(join(cwd, 'node_modules', 'staged-rs', 'schema.json'), 'utf8');
		const rootSchema = readFileSync(join(import.meta.dirname, '..', 'schema.json'), 'utf8');
		assert.equal(bundledSchema, rootSchema, 'bundled schema.json must match root schema.json');
		await manage('npx', ['staged-rs', '--version'], cwd);
		checkLinuxFallbackSelection(cwd);
		if (process.platform === 'linux' && !isMusl) {
			await checkLinuxMuslOverrideInstall(registry, 'npm');
		}
	} else if (manager === 'pnpm' && process.platform === 'linux' && !isMusl) {
		await checkLinuxMuslOverrideInstall(registry, 'pnpm');
	}
	if (isYarnPnp) {
		assert.ok(existsSync(join(cwd, '.pnp.cjs')), 'Yarn PnP must generate .pnp.cjs');
		assert.ok(!existsSync(join(cwd, 'node_modules')), 'Yarn PnP must not create node_modules');
		const version = execFileSync('yarn', ['staged', '--version'], { cwd, env, encoding: 'utf8' });
		assert.equal(version.trim(), `staged ${VERSION}`);
	} else {
		const version = execFileSync(process.execPath, [LAUNCHER, '--version'], { cwd, encoding: 'utf8' });
		assert.equal(version.trim(), `staged ${VERSION}`);
	}

	change(cwd, 'fine');
	const passed = git(cwd, 'commit', '-m', 'a');
	assert.equal(passed.status, 0, passed.stderr);
	assert.equal(git(cwd, 'show', 'HEAD:a.txt').stdout, 'FINE');

	change(cwd, 'fail');
	assert.equal(git(cwd, 'commit', '-m', 'b').status, 1);
	assert.equal(git(cwd, 'show', 'HEAD:a.txt').stdout, 'FINE');

	if (!isWindows && !isYarnPnp) {
		for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
			for (const isForGroup of [false, true]) {
				await interrupt(cwd, signal, isForGroup, '');
				// Older versions of Node.js cannot replace the process.
				const old = '--import=data:text/javascript,process.execve=undefined';
				await interrupt(cwd, signal, isForGroup, old);
			}
		}
	}
	if (manager === 'npm') {
		checkRefusals(cwd);
	}
	console.log(`${manager}: staged-rs ${VERSION} works on ${machine}`);
} finally {
	server.close();
	rmSync(base, { recursive: true, force: true, maxRetries: 5 });
}
