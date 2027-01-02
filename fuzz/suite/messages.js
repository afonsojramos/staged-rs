// staged and lint-staged say the same things in different words, and lint-staged's tests look for
// its words. This adds them after each line of staged that means the same.

const NO_STASH = (reason) =>
	`Skipping backup because \`${reason}\` was used. This might result in data loss.`;

const MEANINGS = [
	[/no (?:staged|changed|tracked) files found/, () => 'could not find any staged files.'],
	[/no (?:staged|changed|tracked) files match/, () => 'could not find any staged files matching configured tasks.'],
	[/no staged configuration found/, () => 'could not find any valid configuration.'],
	[/not inside a git working tree/, () => 'Current directory is not a git directory!'],
	[/Skipping backup because `(--[\w-]+)`/, (flag) =>
		flag === '--diff' ? 'Skipping backup because `--diff` was used.' : NO_STASH(flag)],
	[/hid unstaged changes for [1-9]/, () => 'Hiding unstaged changes to partially staged files…'],
	[/^▶/, () => 'Running tasks for staged files…'],
	[/^ {2}✓ `(.*)` \(/, (command) => `✔ ${command}`],
	[/^ {2}✖ `(.*)` failed/, (command) => `✖ ${command}`],
	[/^ {2}✖ `(.*)` was killed/, (command) => `Task killed: ${command}`],
	[/applying modifications/, () => 'Staging changes from tasks…\nRestoring unstaged changes…'],
	[/Rolling back/, () => 'Reverting to original state because of errors…'],
	[/Merge conflict restoring/, () =>
		'Failed to restore unstaged changes!\nUnstaged changes have been kept back in a patch file:'],
	[/prevented an empty git commit/, () => 'lint-staged prevented an empty git commit.'],
	[/tasks modified files with --fail-on-changes/, () =>
		'lint-staged failed because `--fail-on-changes` was used.'],
	// A task that is a Git command fails, where lint-staged fails when it stages the changes.
	[/Unable to create '.*index\.lock': File exists/, () => 'lint-staged failed due to a git error.'],
	[/failed to read config from stdin/, () => 'Failed to read config from stdin!'],
];

const TIME = /^\[\+[\d.]+ms\] /;
const ANSI = /\x1b\[[0-9;]*m/g;

/** @param {string} output of staged */
export const translate = (output) =>
	output
		.split('\n')
		.flatMap((line) => {
			const text = line.replace(ANSI, '').replace(TIME, '');
			const meanings = MEANINGS.flatMap(([words, meaning]) => {
				const found = words.exec(text);
				return found ? [meaning(...found.slice(1))] : [];
			});
			return [line, ...meanings];
		})
		.join('\n');
