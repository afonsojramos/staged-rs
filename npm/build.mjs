// Writes the npm packages to `npm/dist`: one for each machine with its binary, and `staged-rs`, which
// has them as optional dependencies.
//
// Usage: node npm/build.mjs <binaries>
//
// `<binaries>` has a directory for each target below, with `staged` or `staged.exe` in it.

import { chmodSync, cpSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

/** The musl binaries need no library, but the others are faster in large repositories. */
export const TARGETS = [
	{ target: 'linux-x64', os: ['linux'], cpu: ['x64'], libc: ['glibc'] },
	{ target: 'linux-x64-musl', os: ['linux'], cpu: ['x64'], libc: ['musl'] },
	{ target: 'linux-arm64', os: ['linux'], cpu: ['arm64'], libc: ['glibc'] },
	{ target: 'linux-arm64-musl', os: ['linux'], cpu: ['arm64'], libc: ['musl'] },
	{ target: 'darwin-x64', os: ['darwin'], cpu: ['x64'] },
	{ target: 'darwin-arm64', os: ['darwin'], cpu: ['arm64'] },
	// Not `win32`, because npm refuses new packages with such a name as spam.
	{ target: 'windows-x64', os: ['win32'], cpu: ['x64'] },
	{ target: 'windows-arm64', os: ['win32'], cpu: ['arm64'] },
];

export const binaryName = (target) => (target.startsWith('windows') ? 'staged.exe' : 'staged');

const HERE = import.meta.dirname;
export const DIST = join(HERE, 'dist');
const ROOT = join(HERE, '..');

/** The packages have the version of `staged-cli`. */
export const VERSION = /^version = "(.+)"$/m.exec(
	readFileSync(join(ROOT, 'crates/staged-cli/Cargo.toml'), 'utf8'),
)[1];

const SHARED = {
	version: VERSION,
	license: 'MIT',
	author: 'Afonso Jorge Ramos',
	homepage: 'https://github.com/afonsojramos/staged-rs#readme',
	bugs: 'https://github.com/afonsojramos/staged-rs/issues',
	// npm only accepts a release from the workflow when this is the repository of the workflow.
	repository: { type: 'git', url: 'git+https://github.com/afonsojramos/staged-rs.git' },
};

function writePackage(manifest, readme) {
	const directory = join(DIST, manifest.name);
	mkdirSync(join(directory, 'bin'), { recursive: true });
	writeFileSync(
		join(directory, 'package.json'),
		`${JSON.stringify({ ...manifest, ...SHARED }, null, 2)}\n`,
	);
	writeFileSync(join(directory, 'README.md'), readme);
	cpSync(join(ROOT, 'LICENSE'), join(directory, 'LICENSE'));
	return directory;
}

export function build(binaries) {
	rmSync(DIST, { recursive: true, force: true });
	const optionalDependencies = {};
	for (const { target, ...machine } of TARGETS) {
		const name = `staged-rs-${target}`;
		optionalDependencies[name] = VERSION;
		const directory = writePackage(
			{
				name,
				description: `The ${target} binary of staged-rs`,
				...machine,
				files: ['bin'],
				// Yarn keeps packages in archives, and a binary cannot run from there.
				preferUnplugged: true,
			},
			`# ${name}\n\nThe ${target} binary of [staged-rs](https://www.npmjs.com/package/staged-rs). Install \`staged-rs\` instead of this package.\n`,
		);
		const binary = join(directory, 'bin', binaryName(target));
		cpSync(join(binaries, target, binaryName(target)), binary);
		// Artifacts of GitHub Actions lose this.
		chmodSync(binary, 0o755);
	}
	const directory = writePackage(
		{
			name: 'staged-rs',
			description: 'Run linters, formatters, and other tasks on staged files. A fast, native alternative to lint-staged',
			keywords: ['lint-staged', 'staged', 'pre-commit', 'git', 'hooks', 'lint', 'format'],
			bin: { staged: 'bin/staged.js' },
			files: ['bin', 'schema.json'],
			engines: { node: '>=20' },
			optionalDependencies,
		},
		readFileSync(join(HERE, 'README.md'), 'utf8'),
	);
	cpSync(join(HERE, 'bin'), join(directory, 'bin'), { recursive: true });
	cpSync(join(ROOT, 'schema.json'), join(directory, 'schema.json'));
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
	if (!process.argv[2]) {
		console.error('Usage: node npm/build.mjs <binaries>');
		process.exit(1);
	}
	build(process.argv[2]);
	console.log(`Wrote version ${VERSION} to ${DIST}`);
}
