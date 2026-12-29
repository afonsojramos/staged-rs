import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

import {
	MAX_ISSUE_BODY_SIZE,
	OVERFLOW_MESSAGE,
	PENDING_LABEL,
	RELEASE_NOTES_FILENAME,
	TAGGED_LABEL,
	createCommitReader,
	createGithubClient,
	ensureGithubRelease,
	escapeForDoubleParse,
	extractChangelogSection,
	inspectBumpedCrates,
	listPullRequestsPaginated,
	parseOverflowPointer,
	planReconciliation,
	readConfiguredComponents,
	readConfiguredPackages,
	readCrateVersion,
	runReconcile,
	sanitizePullRequest,
	sanitizeReleasePrBody,
	splitReleaseBody,
	verifyTagTarget,
} from './release-please-guard.mjs';

const PACKAGES = [
	{ path: 'crates/staged-core', component: 'staged-core' },
	{ path: 'crates/staged-cli', component: 'staged-cli' },
];
const COMPONENTS = PACKAGES.map((p) => p.component);

function makeJsonResponse(status, body, headers = {}) {
	const headerMap = new Map(Object.entries(headers).map(([k, v]) => [k.toLowerCase(), v]));
	return {
		status,
		ok: status >= 200 && status < 300,
		headers: { get: (name) => headerMap.get(name.toLowerCase()) ?? null },
		async text() {
			if (body === undefined || body === null) {
				return '';
			}
			return typeof body === 'string' ? body : JSON.stringify(body);
		},
	};
}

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
function simulateReleasePleaseDoubleParse(prBody) {
	function parseOnce(body) {
		const parts = splitReleaseBody(body);
		assert.ok(parts, 'expected valid Release Please delimiter lines');
		const sectionRe = /<details><summary>([^<\n]+)<\/summary>([\s\S]*?)<\/details>/g;
		const releases = [];
		for (const match of parts.content.matchAll(sectionRe)) {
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

test('reads configured packages and components from repository release-please-config.json', () => {
	const text = readFileSync(new URL('../../release-please-config.json', import.meta.url), 'utf8');
	assert.deepEqual(readConfiguredComponents(text), ['staged-core', 'staged-cli']);
	assert.deepEqual(readConfiguredPackages(text), PACKAGES);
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

	const sanitized = sanitizeReleasePrBody(body, COMPONENTS, {
		mode: 'merged',
		expectedVersions: { 'staged-core': '0.5.0', 'staged-cli': '0.5.0' },
	});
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
	assert.match(releases[1].notes, /Result<Vec<PathBuf>, Error>/);

	const second = sanitizeReleasePrBody(sanitized.body, COMPONENTS, {
		mode: 'merged',
		expectedVersions: { 'staged-core': '0.5.0', 'staged-cli': '0.5.0' },
	});
	assert.equal(second.changed, false);
});

test('quoted line-start heading for next component (fenced or unfenced) never publishes wrong version', () => {
	// Fenced example quoting staged-core: 0.7.0 inside staged-cli 0.6.0 notes.
	const fencedQuoted = `:robot: I have created a release *beep* *boop*
---


<details><summary>staged-cli: 0.6.0</summary>

### Bug Fixes

* example:
\`\`\`markdown
<details><summary>staged-core: 0.7.0</summary>
fake notes
</details>
\`\`\`
</details>

<details><summary>staged-core: 0.6.0</summary>

### Bug Fixes

* real core fix
</details>

---
footer`;

	const sanitizedFenced = sanitizeReleasePrBody(fencedQuoted, COMPONENTS, {
		mode: 'merged',
		expectedVersions: { 'staged-core': '0.6.0', 'staged-cli': '0.6.0' },
	});
	assert.equal(sanitizedFenced.changed, true);
	assert.equal(sanitizedFenced.rebuilt, false);
	const releasesFenced = simulateReleasePleaseDoubleParse(sanitizedFenced.body);
	assert.deepEqual(
		releasesFenced.map((r) => [r.component, r.version]),
		[
			['staged-cli', '0.6.0'],
			['staged-core', '0.6.0'],
		],
	);
	assert.match(releasesFenced[0].notes, /staged-core: 0\.7\.0/);
	assert.match(releasesFenced[1].notes, /real core fix/);

	// Unfenced line-start heading quoting a DIFFERENT version (0.7.0) with a quoted </details> before it.
	const unfencedWrongVersion = `:robot: I have created a release *beep* *boop*
---


<details><summary>staged-cli: 0.6.0</summary>

### Bug Fixes

* mention </details> and:
<details><summary>staged-core: 0.7.0</summary>
fake
</details>
</details>

<details><summary>staged-core: 0.6.0</summary>

### Bug Fixes

* real core fix
</details>

---
footer`;

	const sanitizedWrongVer = sanitizeReleasePrBody(unfencedWrongVersion, COMPONENTS, {
		mode: 'merged',
		expectedVersions: { 'staged-core': '0.6.0', 'staged-cli': '0.6.0' },
	});
	const releasesWrongVer = simulateReleasePleaseDoubleParse(sanitizedWrongVer.body);
	assert.deepEqual(
		releasesWrongVer.map((r) => [r.component, r.version]),
		[
			['staged-cli', '0.6.0'],
			['staged-core', '0.6.0'],
		],
	);

	// Unfenced line-start heading quoting the EXACT SAME version (0.6.0) -> ambiguous -> rebuilt from changelogs.
	const unfencedSameVersion = unfencedWrongVersion.replace('staged-core: 0.7.0', 'staged-core: 0.6.0');
	const fallbackSections = [
		{ component: 'staged-cli', version: '0.6.0', notes: '## [0.6.0](https://example.com)\n\n* clean cli note <T>' },
		{ component: 'staged-core', version: '0.6.0', notes: '## [0.6.0](https://example.com)\n\n* clean core note <U>' },
	];
	const rebuilt = sanitizeReleasePrBody(unfencedSameVersion, COMPONENTS, {
		mode: 'merged',
		expectedVersions: { 'staged-core': '0.6.0', 'staged-cli': '0.6.0' },
		fallbackSections,
	});
	assert.equal(rebuilt.changed, true);
	assert.equal(rebuilt.rebuilt, true);
	const releasesRebuilt = simulateReleasePleaseDoubleParse(rebuilt.body);
	assert.deepEqual(
		releasesRebuilt.map((r) => [r.component, r.version]),
		[
			['staged-cli', '0.6.0'],
			['staged-core', '0.6.0'],
		],
	);
	assert.match(releasesRebuilt[0].notes, /clean cli note <T>/);
	assert.match(releasesRebuilt[1].notes, /clean core note <U>/);
});

test('open mode escapes only raw <details> tags and leaves unrelated generics untouched', () => {
	const body = `:robot: release
---

<details><summary>staged-cli: 0.6.0</summary>

* use \`Option<OsString>\` and \`<details>\`
</details>

<details><summary>staged-core: 0.6.0</summary>

* use \`Option<OsString>\`
</details>

---
footer`;

	const sanitized = sanitizeReleasePrBody(body, COMPONENTS, { mode: 'open' });
	assert.equal(sanitized.changed, true);
	assert.equal(sanitized.sectionsChanged, 1);
	assert.match(sanitized.body, /use `Option<OsString>` and `&lt;details>`/);
	assert.doesNotMatch(sanitized.body, /&amp;lt;/);
});

test('handles Release Please pre-escaped entities, numeric entities, CRLF, and idempotency', () => {
	const sample = 'Option<OsString> &lt;path&gt; &#60;x&#62; &#x3c;y&#x3e; &CancelToken a && b > quote';
	const once = escapeForDoubleParse(sample);
	assert.equal(escapeForDoubleParse(once), once);

	const crlfNoFooter =
		':robot: release\r\n---\r\n\r\n<details><summary>staged-cli: 0.6.0</summary>\r\n\r\n* Option<OsString>\r\n</details>';
	const sanitized = sanitizeReleasePrBody(crlfNoFooter, COMPONENTS, { mode: 'merged' });
	assert.equal(sanitized.changed, true);
	assert.equal(sanitized.body.endsWith('</details>'), true);
});

test('sanitizes overflow release-notes.md file and spills bodies that grow past 65536 chars', async () => {
	const owner = 'afonsojramos';
	const repo = 'staged-rs';
	const overflowUrl = `https://github.com/${owner}/${repo}/blob/release-please--branches--main--release-notes/${RELEASE_NOTES_FILENAME}`;
	assert.deepEqual(parseOverflowPointer(`${OVERFLOW_MESSAGE} ${overflowUrl}`, owner, repo), {
		branchName: 'release-please--branches--main--release-notes',
		url: overflowUrl,
	});
	// Rejects pointer to a different repo.
	assert.equal(
		parseOverflowPointer(`${OVERFLOW_MESSAGE} https://github.com/other/repo/blob/main/${RELEASE_NOTES_FILENAME}`, owner, repo),
		null,
	);

	// Case 1: Existing overflow pointer -> reads and updates release-notes.md on overflow branch.
	const overflowNotes = `:robot: release
---

<details><summary>staged-cli: 0.6.0</summary>

* handle \`<details>\` and Option<OsString>
</details>

<details><summary>staged-core: 0.6.0</summary>

* handle Option<OsString>
</details>

---
footer`;
	let updatedOverflowContent = null;
	const calls1 = [];
	const client1 = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url, init) => {
			calls1.push(`${init.method} ${url}`);
			if (init.method === 'GET' && url.includes(`/contents/${RELEASE_NOTES_FILENAME}?ref=release-please--branches--main--release-notes`)) {
				return makeJsonResponse(200, {
					encoding: 'base64',
					sha: 'blob-sha-1',
					content: Buffer.from(overflowNotes, 'utf8').toString('base64'),
				});
			}
			if (init.method === 'PUT' && url.includes(`/contents/${RELEASE_NOTES_FILENAME}`)) {
				const parsed = JSON.parse(init.body);
				assert.equal(parsed.sha, 'blob-sha-1');
				updatedOverflowContent = Buffer.from(parsed.content, 'base64').toString('utf8');
				return makeJsonResponse(200, { content: { sha: 'blob-sha-2' } });
			}
			throw new Error(`Unexpected call: ${init.method} ${url}`);
		},
	});
	const commitReaderStub = {
		async getParents() {
			return ['parent-sha'];
		},
		async readFile(sha, path) {
			if (path.endsWith('Cargo.toml')) {
				return { status: 'found', content: `[package]\nversion = "${sha === 'merge-sha' ? '0.6.0' : '0.5.0'}"\n` };
			}
			return { status: 'found', content: '# Changelog\n\n## [0.6.0](https://example.com)\n\n* fix\n' };
		},
	};
	const outcome1 = await sanitizePullRequest(
		client1,
		commitReaderStub,
		owner,
		repo,
		{
			number: 50,
			body: `${OVERFLOW_MESSAGE} ${overflowUrl}`,
			merge_commit_sha: 'merge-sha',
			head: { ref: 'release-please--branches--main' },
		},
		PACKAGES,
		{ mode: 'merged', baseBranch: 'main' },
	);
	assert.equal(outcome1.changed, true);
	assert.equal(outcome1.overflow, true);
	assert.ok(updatedOverflowContent);
	const overflowReleases = simulateReleasePleaseDoubleParse(updatedOverflowContent);
	assert.deepEqual(
		overflowReleases.map((r) => [r.component, r.version]),
		[
			['staged-cli', '0.6.0'],
			['staged-core', '0.6.0'],
		],
	);

	// Case 2: Body under 65536 chars that grows past 65536 chars after escaping -> spills to overflow branch.
	const filler = '<T>'.repeat(10_000); // 30,000 raw chars -> 150,000 escaped chars!
	assert.ok(filler.length < MAX_ISSUE_BODY_SIZE);
	const nearLimitBody = `:robot: release
---

<details><summary>staged-cli: 0.6.0</summary>

* ${filler}
</details>

<details><summary>staged-core: 0.6.0</summary>

* core fix
</details>

---
footer`;
	assert.ok(nearLimitBody.length < MAX_ISSUE_BODY_SIZE);

	let createdBranch = null;
	let spilledBody = null;
	let patchedPrBody = null;
	const client2 = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url, init) => {
			if (init.method === 'GET' && url.includes(`/contents/${RELEASE_NOTES_FILENAME}?ref=release-please--branches--main--release-notes`)) {
				return makeJsonResponse(404, { message: 'Not Found' });
			}
			if (init.method === 'GET' && url.includes('/git/ref/heads/release-please--branches--main--release-notes')) {
				return makeJsonResponse(404, { message: 'Not Found' });
			}
			if (init.method === 'GET' && url.includes('/git/ref/heads/main')) {
				return makeJsonResponse(200, { object: { sha: 'main-head-sha' } });
			}
			if (init.method === 'POST' && url.endsWith('/git/refs')) {
				createdBranch = JSON.parse(init.body);
				return makeJsonResponse(201, createdBranch);
			}
			if (init.method === 'PUT' && url.includes(`/contents/${RELEASE_NOTES_FILENAME}`)) {
				const parsed = JSON.parse(init.body);
				spilledBody = Buffer.from(parsed.content, 'base64').toString('utf8');
				return makeJsonResponse(201, { content: { sha: 'new-blob' } });
			}
			if (init.method === 'PATCH' && url.endsWith('/pulls/51')) {
				patchedPrBody = JSON.parse(init.body).body;
				return makeJsonResponse(200, { number: 51 });
			}
			throw new Error(`Unexpected call: ${init.method} ${url}`);
		},
	});
	const outcome2 = await sanitizePullRequest(
		client2,
		commitReaderStub,
		owner,
		repo,
		{
			number: 51,
			body: nearLimitBody,
			merge_commit_sha: 'merge-sha',
			head: { ref: 'release-please--branches--main' },
		},
		PACKAGES,
		{ mode: 'merged', baseBranch: 'main' },
	);
	assert.equal(outcome2.changed, true);
	assert.equal(outcome2.overflow, true);
	assert.equal(createdBranch.ref, 'refs/heads/release-please--branches--main--release-notes');
	assert.ok(spilledBody.length > MAX_ISSUE_BODY_SIZE);
	assert.match(patchedPrBody, /^This release is too large to preview/);
	assert.equal(patchedPrBody.length < 300, true);
});

test('paginates closed PRs counting merged separately and open PRs in updated-desc order', async () => {
	const seenUrls = [];
	const client = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url) => {
			seenUrls.push(url);
			if (url.includes('state=closed') && !url.includes('page=2')) {
				// 3 unmerged closed PRs + 1 merged PR, with next page containing pending merged PR.
				return makeJsonResponse(
					200,
					[
						{ number: 101, merged_at: null },
						{ number: 102, merged_at: null },
						{ number: 103, merged_at: null },
						{ number: 104, merged_at: '2026-12-29T01:00:00Z', labels: [] },
					],
					{ link: '<https://api.github.com/repos/o/r/pulls?state=closed&page=2>; rel="next"' },
				);
			}
			if (url.includes('state=closed&page=2')) {
				return makeJsonResponse(200, [
					{ number: 105, merged_at: '2026-12-28T01:00:00Z', labels: [{ name: PENDING_LABEL }] },
					{ number: 106, merged_at: '2026-12-27T01:00:00Z', labels: [] },
				]);
			}
			if (url.includes('state=open') && !url.includes('page=2')) {
				return makeJsonResponse(
					200,
					[{ number: 201, labels: [] }],
					{ link: '<https://api.github.com/repos/o/r/pulls?state=open&page=2>; rel="next"' },
				);
			}
			if (url.includes('state=open&page=2')) {
				return makeJsonResponse(200, [{ number: 202, labels: [{ name: PENDING_LABEL }] }]);
			}
			throw new Error(`Unexpected URL: ${url}`);
		},
	});

	const merged = await listPullRequestsPaginated(client, 'o', 'r', {
		state: 'closed',
		baseBranch: 'main',
		maxMerged: 2,
	});
	assert.deepEqual(
		merged.map((p) => p.number),
		[104, 105],
	);

	const open = await listPullRequestsPaginated(client, 'o', 'r', {
		state: 'open',
		baseBranch: 'main',
	});
	assert.deepEqual(
		open.map((p) => p.number),
		[201, 202],
	);
	assert.match(seenUrls[2], /sort=updated&direction=desc/);
});

test('inspectBumpedCrates uses authenticated Contents API when local history is incomplete and rejects lookup failures', async () => {
	// Missing parent commit locally -> falls back to authenticated GitHub API.
	const client = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url) => {
			if (url.endsWith('/commits/target-sha')) {
				return makeJsonResponse(200, { parents: [{ sha: 'parent-sha' }] });
			}
			if (url.includes('/contents/crates/staged-core/Cargo.toml?ref=target-sha')) {
				return makeJsonResponse(200, {
					encoding: 'base64',
					content: Buffer.from('[package]\nversion = "0.6.0"\n').toString('base64'),
				});
			}
			if (url.includes('/contents/crates/staged-core/Cargo.toml?ref=parent-sha')) {
				return makeJsonResponse(200, {
					encoding: 'base64',
					content: Buffer.from('[package]\nversion = "0.5.0"\n').toString('base64'),
				});
			}
			if (url.includes('/contents/crates/staged-cli/Cargo.toml?ref=target-sha')) {
				return makeJsonResponse(200, {
					encoding: 'base64',
					content: Buffer.from('[package]\nversion = "0.5.0"\n').toString('base64'),
				});
			}
			if (url.includes('/contents/crates/staged-cli/Cargo.toml?ref=parent-sha')) {
				return makeJsonResponse(200, {
					encoding: 'base64',
					content: Buffer.from('[package]\nversion = "0.5.0"\n').toString('base64'),
				});
			}
			throw new Error(`Unexpected URL: ${url}`);
		},
	});
	const reader = createCommitReader(client, 'o', 'r', { useLocalGit: false });
	const inspected = await inspectBumpedCrates(reader, PACKAGES, 'target-sha');
	assert.equal(inspected.versions.get('staged-core').bumped, true);
	assert.equal(inspected.versions.get('staged-cli').bumped, false);

	// Failed parent lookup (HTTP 500) must throw rather than looking like a version bump.
	const failingClient = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url) => {
			if (url.endsWith('/commits/target-sha')) {
				return makeJsonResponse(200, { parents: [{ sha: 'parent-sha' }] });
			}
			if (url.includes('ref=target-sha')) {
				return makeJsonResponse(200, {
					encoding: 'base64',
					content: Buffer.from('[package]\nversion = "0.5.0"\n').toString('base64'),
				});
			}
			return makeJsonResponse(500, 'Internal Server Error');
		},
	});
	const failingReader = createCommitReader(failingClient, 'o', 'r', { useLocalGit: false });
	await assert.rejects(
		() => inspectBumpedCrates(failingReader, PACKAGES, 'target-sha'),
		/Failed to read crates\/staged-core\/Cargo\.toml at parent-sha \(500\)/,
	);
});

test('ensureGithubRelease handles 422 already_exists by verifying tag target and rejects wrong-commit tags', async () => {
	// Case 1: GET 404 -> POST 422 already_exists -> GET 200 -> annotated tag dereferences to expected SHA.
	let getCount = 0;
	const client1 = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url, init) => {
			if (init.method === 'GET' && url.includes('/releases/tags/staged-core-v0.6.0')) {
				getCount++;
				return getCount === 1
					? makeJsonResponse(404, { message: 'Not Found' })
					: makeJsonResponse(200, { tag_name: 'staged-core-v0.6.0' });
			}
			if (init.method === 'POST' && url.endsWith('/releases')) {
				return makeJsonResponse(422, {
					message: 'Validation Failed',
					errors: [{ field: 'tag_name', code: 'already_exists' }],
				});
			}
			if (init.method === 'GET' && url.includes('/git/ref/tags/staged-core-v0.6.0')) {
				return makeJsonResponse(200, { object: { type: 'tag', sha: 'tag-obj-sha' } });
			}
			if (init.method === 'GET' && url.includes('/git/tags/tag-obj-sha')) {
				return makeJsonResponse(200, { object: { type: 'commit', sha: 'expected-sha' } });
			}
			throw new Error(`Unexpected: ${init.method} ${url}`);
		},
	});
	const res = await ensureGithubRelease(client1, 'o', 'r', {
		tag: 'staged-core-v0.6.0',
		targetSha: 'expected-sha',
		title: 'staged-core: v0.6.0',
		body: 'notes',
		latest: false,
	});
	assert.equal(res.created, false);

	// Case 2: Existing release whose tag points to a DIFFERENT commit -> must reject!
	const client2 = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url) => {
			if (url.includes('/releases/tags/staged-cli-v0.6.0')) {
				return makeJsonResponse(200, { tag_name: 'staged-cli-v0.6.0' });
			}
			if (url.includes('/git/ref/tags/staged-cli-v0.6.0')) {
				return makeJsonResponse(200, { object: { type: 'commit', sha: 'wrong-sha' } });
			}
			throw new Error(`Unexpected: ${url}`);
		},
	});
	await assert.rejects(
		() =>
			ensureGithubRelease(client2, 'o', 'r', {
				tag: 'staged-cli-v0.6.0',
				targetSha: 'expected-sha',
				title: 'staged-cli: v0.6.0',
				body: 'notes',
				latest: true,
			}),
		/Tag staged-cli-v0\.6\.0 points to wrong-sha, expected expected-sha/,
	);

	// Case 3: Other 422 validation errors (not already_exists) must still fail immediately.
	const client3 = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url, init) => {
			if (init.method === 'GET' && url.includes('/releases/tags/')) {
				return makeJsonResponse(404, { message: 'Not Found' });
			}
			if (init.method === 'POST' && url.endsWith('/releases')) {
				return makeJsonResponse(422, {
					message: 'Validation Failed',
					errors: [{ field: 'target_commitish', code: 'invalid' }],
				});
			}
			throw new Error(`Unexpected: ${init.method} ${url}`);
		},
	});
	await assert.rejects(
		() =>
			ensureGithubRelease(client3, 'o', 'r', {
				tag: 'staged-cli-v0.6.0',
				targetSha: 'expected-sha',
				title: 'staged-cli: v0.6.0',
				body: 'notes',
				latest: true,
			}),
		/Failed to create missing release staged-cli-v0\.6\.0 \(422\)/,
	);
});

test('runReconcile resumes tagged release commits on rerun while skipping ordinary pushes', async () => {
	const dir = mkdtempSync(join(tmpdir(), 'rp-guard-'));
	try {
		// 1. Rerun of a release merge commit where Release Please already applied `autorelease: tagged`
		//    and created staged-cli-v0.6.0, leaving staged-core-v0.6.0 missing.
		const outputFile1 = join(dir, 'out1.txt');
		const createdReleases = [];
		const client1 = createGithubClient('tok', {
			sleepImpl: async () => {},
			fetchImpl: async (url, init) => {
				if (url.endsWith('/commits/release-sha/pulls')) {
					return makeJsonResponse(200, [
						{
							number: 41,
							merged_at: '2026-12-29T02:00:00Z',
							base: { ref: 'main' },
							labels: [{ name: TAGGED_LABEL }],
						},
					]);
				}
				if (init.method === 'GET' && url.includes('/releases/tags/staged-core-v0.6.0')) {
					return makeJsonResponse(404, { message: 'Not Found' });
				}
				if (init.method === 'POST' && url.endsWith('/releases')) {
					const payload = JSON.parse(init.body);
					createdReleases.push(payload.tag_name);
					return makeJsonResponse(201, payload);
				}
				if (init.method === 'GET' && url.includes('/releases/tags/staged-cli-v0.6.0')) {
					return makeJsonResponse(200, { tag_name: 'staged-cli-v0.6.0' });
				}
				if (init.method === 'GET' && url.includes('/git/ref/tags/staged-cli-v0.6.0')) {
					return makeJsonResponse(200, { object: { type: 'commit', sha: 'release-sha' } });
				}
				throw new Error(`Unexpected: ${init.method} ${url}`);
			},
		});
		const reader1 = {
			async getParents() {
				return ['prev-sha'];
			},
			async readFile(sha, path) {
				if (path.endsWith('Cargo.toml')) {
					return { status: 'found', content: `[package]\nversion = "${sha === 'release-sha' ? '0.6.0' : '0.5.0'}"\n` };
				}
				return { status: 'found', content: '# Changelog\n\n## [0.6.0](https://example.com)\n\n* feature\n' };
			},
		};
		const plan1 = await runReconcile({
			client: client1,
			commitReader: reader1,
			owner: 'o',
			repo: 'r',
			sha: 'release-sha',
			baseBranch: 'main',
			packages: PACKAGES,
			outputPath: outputFile1,
			rpOutputs: {
				coreReleased: false,
				cliReleased: false,
				coreVersion: '',
				cliVersion: '',
				coreSha: '',
				cliSha: '',
				cliTag: '',
			},
		});
		assert.deepEqual(createdReleases, ['staged-core-v0.6.0']);
		assert.equal(plan1.outputs.core_released, 'true');
		assert.equal(plan1.outputs.cli_released, 'true');
		assert.equal(plan1.outputs.cli_tag, 'staged-cli-v0.6.0');
		assert.match(readFileSync(outputFile1, 'utf8'), /core_released=true/);

		// 2. Ordinary non-release push (no `autorelease: tagged` merged PR) -> emits empty outputs.
		const outputFile2 = join(dir, 'out2.txt');
		const client2 = createGithubClient('tok', {
			sleepImpl: async () => {},
			fetchImpl: async (url) => {
				if (url.endsWith('/commits/normal-sha/pulls')) {
					return makeJsonResponse(200, [
						{ number: 44, merged_at: '2026-12-29T03:00:00Z', base: { ref: 'main' }, labels: [] },
					]);
				}
				throw new Error(`Unexpected: ${url}`);
			},
		});
		const plan2 = await runReconcile({
			client: client2,
			commitReader: reader1,
			owner: 'o',
			repo: 'r',
			sha: 'normal-sha',
			baseBranch: 'main',
			packages: PACKAGES,
			outputPath: outputFile2,
			rpOutputs: {
				coreReleased: false,
				cliReleased: false,
				coreVersion: '',
				cliVersion: '',
				coreSha: '',
				cliSha: '',
				cliTag: '',
			},
		});
		assert.equal(plan2.outputs.core_released, '');
		assert.equal(plan2.outputs.cli_released, '');
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test('readCrateVersion, extractChangelogSection, verifyTagTarget, and planReconciliation checks', async () => {
	assert.equal(
		readCrateVersion('[package]\nname = "staged-cli"\nversion = "0.6.0"\n[dependencies]\nstaged-core = "0.6.0"\n'),
		'0.6.0',
	);
	assert.match(
		extractChangelogSection('# Changelog\n\n## [0.6.0](https://example.com)\n\n* fix\n\n## [0.5.0]\n\n* old\n', '0.6.0'),
		/\* fix$/,
	);

	const client = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async () => makeJsonResponse(200, { object: { type: 'commit', sha: 'abc' } }),
	});
	assert.equal(await verifyTagTarget(client, 'o', 'r', 'staged-cli-v0.6.0', 'abc'), 'abc');

	assert.throws(
		() =>
			planReconciliation({
				coreReleased: true,
				cliReleased: true,
				coreVersion: '0.6.0',
				cliVersion: '0.6.0',
				coreSha: 'aaa',
				cliSha: 'bbb',
				cliTag: 'staged-cli-v0.6.0',
			}),
		/different commits/,
	);
});
