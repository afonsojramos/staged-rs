#!/usr/bin/env node

// Takes the place of `bin/lint-staged.js` in a checkout of lint-staged. See `fuzz/suite.py`.

import { spawn } from 'node:child_process';

import { translate } from '../lib/staged-messages.js';

const child = spawn(process.env.STAGED_BIN, [...process.argv.slice(2), '--debug'], {
	stdio: ['inherit', 'pipe', 'pipe'],
});
let output = '';
child.stdout.on('data', (chunk) => (output += chunk));
child.stderr.on('data', (chunk) => (output += chunk));
child.on('close', (code) => {
	process.stderr.write(translate(output));
	process.exitCode = code ?? 1;
	// The tests start this file with `fork`, whose channel would keep it alive.
	process.disconnect?.();
});
