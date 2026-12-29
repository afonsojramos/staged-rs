import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import {
	escapeForDoubleParse,
	extractChangelogSection,
	planReconciliation,
	readConfiguredComponents,
	readCrateVersion,
	sanitizeReleasePrBody,
	splitReleaseBody,
} from './release-please-guard.mjs';

const COMPONENTS = ['staged-core', 'staged-cli'];

// Minimal HTML entity decoder matching the single-pass `decodeHTML` behavior
// used by `node-html-parser` on each `PullRequestBody.parse()` pass.
function decodeHtmlOnce(text) {
	return text.replace(
		/&(?:#0*([0-9]+)|#[xX]0*([0-9a-fA-F]+)|(amp|lt|LT|gt|GT|nvlt|nvgt));?/g,
		(match, dec, hex, named) => {
			if (dec) {
				return String.fromCodePoint(Number.parseInt(dec, 10));
			}
			if (hex) {
				return String.fromCodePoint(Number.parseInt(hex, 16));
			}
			switch (named) {
				case 'amp':
					return '&';
				case 'lt':
				case 'LT':
					return '<';
				case 'gt':
				case 'GT':
					return '>';
				case 'nvlt':
					return '<\u20d2';
				case 'nvgt':
					return '>\u20d2';
				default:
					return match;
			}
		},
	);
}

// Simulates Release Please's two-pass parsing pipeline:
//   Pass 1: `FilePullRequestOverflowHandler.parseOverflow` -> `PullRequestBody.parse` -> `toString()`
//   Pass 2: `BaseStrategy.buildRelease` -> `PullRequestBody.parse`
// Fails if any `<...>` tag exists inside a `<details>` body during either pass.
function simulateReleasePleaseDoubleParse(prBody) {
	function parseOnce(body) {
		const parts = splitReleaseBody(body);
		assert.ok(parts, 'expected valid Release Please delimiter lines');
		const content = parts.content;
		const sectionRe = /<details><summary>([^<\n]+)<\/summary>([\s\S]*?)<\/details>/g;
		const releases = [];
		for (const match of content.matchAll(sectionRe)) {
			const [, summary, rawInner] = match;
			assert.equal(
				rawInner.includes('<'),
				false,
				`raw '<' leaked into node-html-parser for "${summary}": ${rawInner}`,
			);
			const summaryMatch = /^(?<component>.*[^:]):? (?<version>\d+\.\d+\.\d+.*)$/.exec(summary);
			assert.ok(summaryMatch?.groups, `invalid summary: ${summary}`);
			releases.push({
				component: summaryMatch.groups.component,
				version: summaryMatch.groups.version,
				notes: decodeHtmlOnce(rawInner).trim(),
			});
		}
		return {
			releases,
			toString() {
				const notes = releases
					.map((r) => `<details><summary>${r.component}: ${r.version}</summary>\n\n${r.notes}\n</details>`)
					.join('\n\n');
				return `${parts.header}\n---\n\n\n${notes}\n\n---\n${parts.footer}`;
			},
		};
	}

	const pass1 = parseOnce(prBody);
	const pass2 = parseOnce(pass1.toString());
	return pass2.releases;
}

test('reads configured components from repository release-please-config.json', () => {
	const text = readFileSync(new URL('../../release-please-config.json', import.meta.url), 'utf8');
	assert.deepEqual(readConfiguredComponents(text), ['staged-core', 'staged-cli']);
});

test('sanitizes v0.5.0 PR body with Option<OsString> so both components survive double parse', () => {
	const body = `:robot: I have created a release *beep* *boop*
---


<details><summary>staged-cli: 0.5.0</summary>

## [0.5.0](https://github.com/afonsojramos/staged-rs/compare/staged-cli-v0.4.0...staged-cli-v0.5.0) (2026-12-29)


### ⚠ BREAKING CHANGES

* **core:** RunOptions::task_env now stores Option<OsString> values, CommandResolver::started accepts &CancelToken, and RunStatus and RollbackReason are #[non_exhaustive].

### Features

* add \`--diff <range>\` and \`--format <fmt>\` flags
</details>

<details><summary>staged-core: 0.5.0</summary>

## [0.5.0](https://github.com/afonsojramos/staged-rs/compare/staged-core-v0.4.0...staged-core-v0.5.0) (2026-12-29)


### ⚠ BREAKING CHANGES

* **core:** RunOptions::task_env now stores Option<OsString> values and Result<Vec<PathBuf>, Error>.
</details>

---
This PR was generated with [Release Please](https://github.com/googleapis/release-please).`;

	const sanitized = sanitizeReleasePrBody(body, COMPONENTS, { mode: 'merged' });
	assert.equal(sanitized.changed, true);
	assert.equal(sanitized.sectionsChanged, 2);

	const releases = simulateReleasePleaseDoubleParse(sanitized.body);
	assert.deepEqual(
		releases.map((r) => [r.component, r.version]),
		[
			['staged-cli', '0.5.0'],
			['staged-core', '0.5.0'],
		],
	);
	assert.match(releases[0].notes, /Option<OsString>/);
	assert.match(releases[0].notes, /&CancelToken/);
	assert.match(releases[0].notes, /`--diff <range>` and `--format <fmt>`/);
	assert.match(releases[1].notes, /Result<Vec<PathBuf>, Error>/);

	// Idempotency: sanitizing an already sanitized body is a no-op.
	const second = sanitizeReleasePrBody(sanitized.body, COMPONENTS, { mode: 'merged' });
	assert.equal(second.changed, false);
	assert.equal(second.body, sanitized.body);
});

test('handles Release Please pre-escaped &lt;path&gt;, numeric entities, and literal </details>', () => {
	const body = `:robot: I have created a release *beep* *boop*
---


<details><summary>staged-cli: 0.6.0</summary>

### Bug Fixes

* escape &lt;path&gt;, &#60;tag&#62;, &#x3c;hex&#x3e;, and literal \`</details>\` + \`<details>\`
* keep &CancelToken and foo && bar intact
</details>

<details><summary>staged-core: 0.6.0</summary>

### Bug Fixes

* handle &LT;upper&GT; and quote \`<details><summary>staged-cli: 0.5.0</summary>\` safely
</details>

---
footer`;

	const sanitized = sanitizeReleasePrBody(body, COMPONENTS, { mode: 'merged' });
	assert.equal(sanitized.changed, true);
	assert.equal(sanitized.sectionsChanged, 2);

	const releases = simulateReleasePleaseDoubleParse(sanitized.body);
	assert.deepEqual(
		releases.map((r) => r.component),
		['staged-cli', 'staged-core'],
	);
	assert.match(releases[0].notes, /escape <path>, <tag>, <hex>, and literal `<\/details>` \+ `<details>`/);
	assert.match(releases[0].notes, /keep &CancelToken and foo && bar intact/);
	assert.match(releases[1].notes, /handle <upper> and quote `<details><summary>staged-cli: 0\.5\.0<\/summary>` safely/);
});

test('open mode leaves normal generics untouched but escapes raw <details> crash triggers', () => {
	const withGenerics = `:robot: release
---

<details><summary>staged-cli: 0.6.0</summary>

* use \`Option<OsString>\`
</details>

<details><summary>staged-core: 0.6.0</summary>

* use \`Option<OsString>\`
</details>

---
footer`;

	assert.equal(sanitizeReleasePrBody(withGenerics, COMPONENTS, { mode: 'open' }).changed, false);

	const withDetails = withGenerics.replace('Option<OsString>', '<details>');
	const sanitized = sanitizeReleasePrBody(withDetails, COMPONENTS, { mode: 'open' });
	assert.equal(sanitized.changed, true);
	assert.equal(sanitized.sectionsChanged, 1);
	assert.doesNotMatch(sanitized.body, /use `<details>`/);
});

test('single-release PR mode only neutralizes raw <details> tags', () => {
	const safeSingle = `:robot: release
---

## [0.6.0](https://example.com) (2026-12-29)

* use \`Option<OsString>\`

---
footer`;
	assert.equal(sanitizeReleasePrBody(safeSingle, COMPONENTS, { mode: 'merged' }).changed, false);

	const crashingSingle = safeSingle.replace('Option<OsString>', '<details>');
	const sanitized = sanitizeReleasePrBody(crashingSingle, COMPONENTS, { mode: 'merged' });
	assert.equal(sanitized.changed, true);
	assert.match(sanitized.body, /use `&lt;details>`/);
});

test('escapeForDoubleParse is strictly idempotent', () => {
	const sample = 'Option<OsString> &lt;path&gt; &#60;x&#62; &#x3c;y&#x3e; &CancelToken a && b > quote';
	const once = escapeForDoubleParse(sample);
	const twice = escapeForDoubleParse(once);
	assert.equal(twice, once);
});

test('readCrateVersion reads only [package].version', () => {
	const toml = `
[package]
name = "staged-cli"
version = "0.6.0"

[dependencies]
staged-core = { version = "0.6.0", path = "../staged-core" }
`;
	assert.equal(readCrateVersion(toml), '0.6.0');
});

test('extractChangelogSection extracts the requested version block', () => {
	const changelog = `# Changelog

## [0.6.0](https://example.com/compare/0.5.0...0.6.0) (2026-12-30)

### Features

* new feature

## [0.5.0](https://example.com/compare/0.4.0...0.5.0) (2026-12-29)

### Bug Fixes

* older fix
`;
	const section = extractChangelogSection(changelog, '0.6.0');
	assert.match(section, /^## \[0\.6\.0\]/);
	assert.match(section, /\* new feature$/);
	assert.doesNotMatch(section, /0\.5\.0\)/);
});

test('handles CRLF line endings and missing closing delimiter without losing lines', () => {
	const crlfNoFooter = ':robot: release\r\n---\r\n\r\n<details><summary>staged-cli: 0.6.0</summary>\r\n\r\n* Option<OsString>\r\n</details>';
	const sanitized = sanitizeReleasePrBody(crlfNoFooter, COMPONENTS, { mode: 'merged' });
	assert.equal(sanitized.changed, true);
	assert.match(sanitized.body, /Option&amp;lt;OsString&amp;gt;/);
	assert.equal(sanitized.body.endsWith('</details>'), true);
});

test('planReconciliation fills in missed staged-core or staged-cli release when bumped', () => {
	const missedCore = planReconciliation({
		coreReleased: false,
		cliReleased: true,
		coreVersion: '',
		cliVersion: '0.5.0',
		coreSha: '',
		cliSha: 'abc123',
		cliTag: 'staged-cli-v0.5.0',
		manifestCoreVersion: '0.5.0',
		prevCoreVersion: '0.4.0',
		manifestCliVersion: '0.5.0',
		prevCliVersion: '0.4.0',
	});
	assert.equal(missedCore.missing.length, 1);
	assert.equal(missedCore.missing[0].tag, 'staged-core-v0.5.0');
	assert.equal(missedCore.missing[0].latest, false);
	assert.equal(missedCore.outputs.core_released, 'true');
	assert.equal(missedCore.outputs.core_version, '0.5.0');
	assert.equal(missedCore.outputs.core_sha, 'abc123');

	const missedCli = planReconciliation({
		coreReleased: true,
		cliReleased: false,
		coreVersion: '0.6.0',
		cliVersion: '',
		coreSha: 'def456',
		cliSha: '',
		cliTag: '',
		manifestCoreVersion: '0.6.0',
		prevCoreVersion: '0.5.0',
		manifestCliVersion: '0.6.0',
		prevCliVersion: '0.5.0',
	});
	assert.equal(missedCli.missing.length, 1);
	assert.equal(missedCli.missing[0].tag, 'staged-cli-v0.6.0');
	assert.equal(missedCli.missing[0].latest, true);
	assert.equal(missedCli.outputs.cli_released, 'true');
	assert.equal(missedCli.outputs.cli_tag, 'staged-cli-v0.6.0');

	// Does not invent a release for a crate whose version did not bump.
	const coreUnchanged = planReconciliation({
		coreReleased: false,
		cliReleased: true,
		coreVersion: '',
		cliVersion: '0.5.1',
		coreSha: '',
		cliSha: 'abc123',
		cliTag: 'staged-cli-v0.5.1',
		manifestCoreVersion: '0.5.0',
		prevCoreVersion: '0.5.0',
		manifestCliVersion: '0.5.1',
		prevCliVersion: '0.5.0',
	});
	assert.equal(coreUnchanged.missing.length, 0);
	assert.equal(coreUnchanged.outputs.core_released, '');

	assert.throws(
		() =>
			planReconciliation({
				coreReleased: true,
				cliReleased: true,
				coreVersion: '0.5.0',
				cliVersion: '0.5.0',
				coreSha: 'aaa',
				cliSha: 'bbb',
				cliTag: 'staged-cli-v0.5.0',
			}),
		/different commits/,
	);
});
