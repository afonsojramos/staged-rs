import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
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
		let lastEnd = 0;
		for (const match of parts.content.matchAll(sectionRe)) {
			const between = parts.content.slice(lastEnd, match.index);
			assert.equal(
				between.includes('<'),
				false,
				`unexpected raw '<' outside <details> sections: ${between}`,
			);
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
			lastEnd = match.index + match[0].length;
		}
		assert.equal(
			parts.content.slice(lastEnd).includes('<'),
			false,
			`unexpected raw '<' after last <details> section`,
		);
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

test('quoted headings in prefix, inside sections, or between sections never publish wrong versions', () => {
	const fallbackSections = [
		{ component: 'staged-cli', version: '0.6.0', notes: '## [0.6.0](https://example.com)\n\n* clean cli note <T>' },
		{ component: 'staged-core', version: '0.6.0', notes: '## [0.6.0](https://example.com)\n\n* clean core note <U>' },
	];

	// 1. Fenced quoted heading BEFORE the first real section (prefix injection).
	const prefixFenced = `:robot: I have created a release *beep* *boop*
---

\`\`\`markdown
<details><summary>staged-core: 0.7.0</summary>
fake prefix notes
</details>
\`\`\`

<details><summary>staged-cli: 0.6.0</summary>

* cli fix
</details>

<details><summary>staged-core: 0.6.0</summary>

* core fix
</details>

---
footer`;
	const rebuiltPrefix = sanitizeReleasePrBody(prefixFenced, COMPONENTS, {
		mode: 'merged',
		expectedVersions: { 'staged-core': '0.6.0', 'staged-cli': '0.6.0' },
		fallbackSections,
	});
	assert.equal(rebuiltPrefix.changed, true);
	assert.equal(rebuiltPrefix.rebuilt, true);
	assert.deepEqual(
		simulateReleasePleaseDoubleParse(rebuiltPrefix.body).map((r) => [r.component, r.version]),
		[
			['staged-cli', '0.6.0'],
			['staged-core', '0.6.0'],
		],
	);

	// 2. Unfenced quoted heading BEFORE the first real section.
	const prefixUnfenced = prefixFenced.replaceAll('```markdown\n', '').replaceAll('```\n', '');
	const rebuiltUnfencedPrefix = sanitizeReleasePrBody(prefixUnfenced, COMPONENTS, {
		mode: 'merged',
		expectedVersions: { 'staged-core': '0.6.0', 'staged-cli': '0.6.0' },
		fallbackSections,
	});
	assert.equal(rebuiltUnfencedPrefix.changed, true);
	assert.equal(rebuiltUnfencedPrefix.rebuilt, true);
	assert.deepEqual(
		simulateReleasePleaseDoubleParse(rebuiltUnfencedPrefix.body).map((r) => [r.component, r.version]),
		[
			['staged-cli', '0.6.0'],
			['staged-core', '0.6.0'],
		],
	);

	// 3. Fenced quoted heading inside CLI notes for a different version (0.7.0).
	const fencedInside = `:robot: I have created a release *beep* *boop*
---


<details><summary>staged-cli: 0.6.0</summary>

* example:
\`\`\`markdown
<details><summary>staged-core: 0.7.0</summary>
fake notes
</details>
\`\`\`
</details>

<details><summary>staged-core: 0.6.0</summary>

* real core fix
</details>

---
footer`;
	const sanitizedInside = sanitizeReleasePrBody(fencedInside, COMPONENTS, {
		mode: 'merged',
		expectedVersions: { 'staged-core': '0.6.0', 'staged-cli': '0.6.0' },
		fallbackSections,
	});
	assert.equal(sanitizedInside.changed, true);
	assert.deepEqual(
		simulateReleasePleaseDoubleParse(sanitizedInside.body).map((r) => [r.component, r.version]),
		[
			['staged-cli', '0.6.0'],
			['staged-core', '0.6.0'],
		],
	);

	// 4. Unfenced same-version quoted heading inside CLI notes -> ambiguous -> rebuilt from changelogs.
	const unfencedSameVersion = `:robot: I have created a release *beep* *boop*
---


<details><summary>staged-cli: 0.6.0</summary>

* mention </details> and:
<details><summary>staged-core: 0.6.0</summary>
fake
</details>
</details>

<details><summary>staged-core: 0.6.0</summary>

* real
</details>

---
footer`;
	const rebuiltSameVer = sanitizeReleasePrBody(unfencedSameVersion, COMPONENTS, {
		mode: 'merged',
		expectedVersions: { 'staged-core': '0.6.0', 'staged-cli': '0.6.0' },
		fallbackSections,
	});
	assert.equal(rebuiltSameVer.rebuilt, true);
	assert.deepEqual(
		simulateReleasePleaseDoubleParse(rebuiltSameVer.body).map((r) => [r.component, r.version]),
		[
			['staged-cli', '0.6.0'],
			['staged-core', '0.6.0'],
		],
	);
});

test('open mode handles ordinary sections and ambiguous quoted headings without leaving summary-less <details>', () => {
	const ordinaryOpen = `:robot: release
---

<details><summary>staged-cli: 0.6.0</summary>

* use \`Option<OsString>\` and \`<details>\`
</details>

<details><summary>staged-core: 0.6.0</summary>

* use \`Option<OsString>\`
</details>

---
footer`;
	const sanitizedOrdinary = sanitizeReleasePrBody(ordinaryOpen, COMPONENTS, { mode: 'open' });
	assert.equal(sanitizedOrdinary.changed, true);
	assert.match(sanitizedOrdinary.body, /use `Option<OsString>` and `&lt;details>`/);
	assert.doesNotMatch(sanitizedOrdinary.body, /&amp;lt;/);

	// Ambiguous open PR: unfenced sample staged-core 0.7.0 + literal <details></details> before real close.
	const ambiguousOpen = `:robot: release
---

<details><summary>staged-cli: 0.6.0</summary>

* sample:
<details><summary>staged-core: 0.7.0</summary>
sample
</details>
* and literal <details></details>
</details>

<details><summary>staged-core: 0.6.0</summary>

* real core with \`Option<OsString>\`
</details>

---
footer`;
	const sanitizedAmbiguous = sanitizeReleasePrBody(ambiguousOpen, COMPONENTS, { mode: 'open' });
	assert.equal(sanitizedAmbiguous.changed, true);
	assert.doesNotMatch(sanitizedAmbiguous.body, /<details><\/details>/);
	assert.match(sanitizedAmbiguous.body, /&lt;details><\/details>/);
	assert.match(sanitizedAmbiguous.body, /Option<OsString>/);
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

test('sanitizes overflow notes, rejects/rebuilds stale overflow branch pointers, and spills >65536 bodies', async () => {
	const owner = 'afonsojramos';
	const repo = 'staged-rs';
	const overflowUrl = `https://github.com/${owner}/${repo}/blob/release-please--branches--main--release-notes/${RELEASE_NOTES_FILENAME}`;
	assert.deepEqual(parseOverflowPointer(`${OVERFLOW_MESSAGE} ${overflowUrl}`, owner, repo), {
		branchName: 'release-please--branches--main--release-notes',
		url: overflowUrl,
	});
	assert.equal(
		parseOverflowPointer(`${OVERFLOW_MESSAGE} https://evil.example/${owner}/${repo}/blob/main/${RELEASE_NOTES_FILENAME}`, owner, repo),
		null,
	);

	const commitReaderStub = {
		async getParents() {
			return ['parent-sha'];
		},
		async readFile(sha, path) {
			if (path.endsWith('Cargo.toml')) {
				return { status: 'found', content: `[package]\nversion = "${sha === 'merge-sha' ? '0.6.0' : '0.5.0'}"\n` };
			}
			return { status: 'found', content: '# Changelog\n\n## [0.6.0](https://example.com)\n\n* fix <T>\n' };
		},
	};

	// Case 1: Stale overflow pointer to ANOTHER branch (maintenance) must NEVER PUT to maintenance!
	const staleUrl = `https://github.com/${owner}/${repo}/blob/release-please--branches--maintenance--release-notes/${RELEASE_NOTES_FILENAME}`;
	let patchedStaleBody = null;
	const staleClient = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url, init) => {
			assert.equal(url.includes('maintenance'), false, `must never touch maintenance branch: ${init.method} ${url}`);
			if (init.method === 'PATCH' && url.endsWith('/pulls/52')) {
				patchedStaleBody = JSON.parse(init.body).body;
				return makeJsonResponse(200, { number: 52 });
			}
			throw new Error(`Unexpected call: ${init.method} ${url}`);
		},
	});
	const staleOutcome = await sanitizePullRequest(
		staleClient,
		commitReaderStub,
		owner,
		repo,
		{
			number: 52,
			body: `${OVERFLOW_MESSAGE} ${staleUrl}`,
			merge_commit_sha: 'merge-sha',
			head: { ref: 'release-please--branches--main' },
		},
		PACKAGES,
		{ mode: 'merged', baseBranch: 'main' },
	);
	assert.equal(staleOutcome.rebuilt, true);
	assert.equal(staleOutcome.changed, true);
	assert.deepEqual(
		simulateReleasePleaseDoubleParse(patchedStaleBody).map((r) => [r.component, r.version]),
		[
			['staged-core', '0.6.0'],
			['staged-cli', '0.6.0'],
		],
	);

	// Stale overflow pointer in open mode rejects with an actionable error without touching the wrong branch.
	await assert.rejects(
		() =>
			sanitizePullRequest(
				staleClient,
				commitReaderStub,
				owner,
				repo,
				{
					number: 53,
					body: `${OVERFLOW_MESSAGE} ${staleUrl}`,
					head: { ref: 'release-please--branches--main' },
				},
				PACKAGES,
				{ mode: 'open', baseBranch: 'main' },
			),
		/expected "release-please--branches--main--release-notes"/,
	);

	// Case 2: Body under 65536 chars that grows past 65536 chars after escaping -> spills to expected overflow branch.
	const filler = '<T>'.repeat(10_000);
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
	let createdBranch = null;
	let spilledBody = null;
	let patchedPrBody = null;
	const spillClient = createGithubClient('tok', {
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
				spilledBody = Buffer.from(JSON.parse(init.body).content, 'base64').toString('utf8');
				return makeJsonResponse(201, { content: { sha: 'new-blob' } });
			}
			if (init.method === 'PATCH' && url.endsWith('/pulls/51')) {
				patchedPrBody = JSON.parse(init.body).body;
				return makeJsonResponse(200, { number: 51 });
			}
			throw new Error(`Unexpected call: ${init.method} ${url}`);
		},
	});
	const spillOutcome = await sanitizePullRequest(
		spillClient,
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
	assert.equal(spillOutcome.overflow, true);
	assert.equal(createdBranch.ref, 'refs/heads/release-please--branches--main--release-notes');
	assert.ok(spilledBody.length > MAX_ISSUE_BODY_SIZE);
	assert.match(patchedPrBody, /^This release is too large to preview/);
});

test('local Git commit reader preserves real parent on a shallow boundary and verifies 404 parent commits via API', async () => {
	// Exercise real local Git in a self-contained 2-commit temp repo (works even in
	// shallow fetch-depth=1 CI checkouts) with GIT_SHALLOW_FILE marking HEAD as shallow.
	const dir = mkdtempSync(join(tmpdir(), 'rp-shallow-'));
	try {
		const repoDir = join(dir, 'repo');
		const baseGitEnv = {
			...process.env,
			GIT_CONFIG_NOSYSTEM: '1',
			GIT_CONFIG_GLOBAL: '/dev/null',
			GIT_AUTHOR_NAME: 'Test',
			GIT_AUTHOR_EMAIL: 'test@example.com',
			GIT_COMMITTER_NAME: 'Test',
			GIT_COMMITTER_EMAIL: 'test@example.com',
		};
		execFileSync('git', ['init', '-q', repoDir], { env: baseGitEnv });
		writeFileSync(join(repoDir, 'a.txt'), 'v1\n');
		execFileSync('git', ['-C', repoDir, 'add', 'a.txt'], { env: baseGitEnv });
		execFileSync('git', ['-C', repoDir, '-c', 'commit.gpgsign=false', 'commit', '-q', '-m', 'first'], {
			env: baseGitEnv,
		});
		const realParentSha = execFileSync('git', ['-C', repoDir, 'rev-parse', 'HEAD'], {
			encoding: 'utf8',
			env: baseGitEnv,
		}).trim();
		writeFileSync(join(repoDir, 'a.txt'), 'v2\n');
		execFileSync('git', ['-C', repoDir, 'add', 'a.txt'], { env: baseGitEnv });
		execFileSync('git', ['-C', repoDir, '-c', 'commit.gpgsign=false', 'commit', '-q', '-m', 'second'], {
			env: baseGitEnv,
		});
		const headSha = execFileSync('git', ['-C', repoDir, 'rev-parse', 'HEAD'], {
			encoding: 'utf8',
			env: baseGitEnv,
		}).trim();

		const shallowFile = join(dir, 'shallow');
		writeFileSync(shallowFile, `${headSha}\n`);
		const shallowEnv = {
			...baseGitEnv,
			GIT_DIR: join(repoDir, '.git'),
			GIT_SHALLOW_FILE: shallowFile,
		};

		// Confirm git rev-list --parents hides the parent under GIT_SHALLOW_FILE.
		const revList = execFileSync('git', ['rev-list', '--parents', '-n', '1', headSha], {
			encoding: 'utf8',
			env: shallowEnv,
		}).trim();
		assert.equal(revList, headSha, 'expected git rev-list --parents to hide shallow parent');

		// Our commit reader reads raw commit object headers (`git cat-file -p`), so it
		// MUST still find the real parent SHA!
		const unusedClient = createGithubClient('tok', {
			sleepImpl: async () => {},
			fetchImpl: async () => {
				throw new Error('should not need API when commit object is present locally');
			},
		});
		const localReader = createCommitReader(unusedClient, 'o', 'r', {
			useLocalGit: true,
			gitEnv: shallowEnv,
		});
		const parents = await localReader.getParents(headSha);
		assert.deepEqual(parents, [realParentSha]);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}

	// Contents 404 on an UNREADABLE/NONEXISTENT parent commit must throw (not look like missing file!).
	const badCommitClient = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url) => {
			if (url.endsWith('/commits/target-sha')) {
				return makeJsonResponse(200, { parents: [{ sha: 'unreadable-parent' }] });
			}
			if (url.includes('ref=target-sha')) {
				return makeJsonResponse(200, {
					encoding: 'base64',
					content: Buffer.from('[package]\nversion = "0.5.0"\n').toString('base64'),
				});
			}
			if (url.includes('ref=unreadable-parent')) {
				return makeJsonResponse(404, { message: 'No commit found for the ref' });
			}
			if (url.endsWith('/commits/unreadable-parent')) {
				return makeJsonResponse(422, { message: 'No commit found for SHA' });
			}
			throw new Error(`Unexpected URL: ${url}`);
		},
	});
	const reader = createCommitReader(badCommitClient, 'o', 'r', { useLocalGit: false });
	await assert.rejects(
		() => inspectBumpedCrates(reader, PACKAGES, 'target-sha'),
		/Failed to inspect commit unreadable-parent \(422\)/,
	);
});

test('paginates closed PRs counting merged separately and open PRs in updated-desc order', async () => {
	const seenUrls = [];
	const client = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url) => {
			seenUrls.push(url);
			if (url.includes('state=closed') && !url.includes('page=2')) {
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

test('ensureGithubRelease rejects pre-existing wrong-target tag before POST and verifies tag after 201 and 422', async () => {
	// Case 1: Pre-existing tag on WRONG commit (without a release yet) -> MUST reject BEFORE POST!
	let posted = false;
	const preExistingWrongTagClient = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url, init) => {
			if (init.method === 'GET' && url.includes('/releases/tags/staged-cli-v0.6.0')) {
				return makeJsonResponse(404, { message: 'Not Found' });
			}
			if (init.method === 'GET' && url.includes('/git/ref/tags/staged-cli-v0.6.0')) {
				return makeJsonResponse(200, { object: { type: 'commit', sha: 'old-wrong-sha' } });
			}
			if (init.method === 'POST') {
				posted = true;
				return makeJsonResponse(201, {});
			}
			throw new Error(`Unexpected: ${init.method} ${url}`);
		},
	});
	await assert.rejects(
		() =>
			ensureGithubRelease(preExistingWrongTagClient, 'o', 'r', {
				tag: 'staged-cli-v0.6.0',
				targetSha: 'expected-sha',
				title: 'staged-cli: v0.6.0',
				body: 'notes',
				latest: true,
			}),
		/Tag staged-cli-v0\.6\.0 points to old-wrong-sha, expected expected-sha/,
	);
	assert.equal(posted, false, 'must not POST release when pre-existing tag points elsewhere');

	// Case 2: GET 404 (no release), GET ref 404 (no tag), POST 201, then verifyTagTarget confirms ref -> expected-sha.
	let tagCreated = false;
	const postVerifyClient = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url, init) => {
			if (init.method === 'GET' && url.includes('/releases/tags/staged-core-v0.6.0')) {
				return makeJsonResponse(404, { message: 'Not Found' });
			}
			if (init.method === 'GET' && url.includes('/git/ref/tags/staged-core-v0.6.0')) {
				return tagCreated
					? makeJsonResponse(200, { object: { type: 'commit', sha: 'expected-sha' } })
					: makeJsonResponse(404, { message: 'Not Found' });
			}
			if (init.method === 'POST' && url.endsWith('/releases')) {
				tagCreated = true;
				return makeJsonResponse(201, { tag_name: 'staged-core-v0.6.0' });
			}
			throw new Error(`Unexpected: ${init.method} ${url}`);
		},
	});
	const createdRes = await ensureGithubRelease(postVerifyClient, 'o', 'r', {
		tag: 'staged-core-v0.6.0',
		targetSha: 'expected-sha',
		title: 'staged-core: v0.6.0',
		body: 'notes',
		latest: false,
	});
	assert.equal(createdRes.created, true);

	// Case 3: GET 404 -> POST 422 already_exists -> GET 200 -> annotated tag dereferences to expected-sha.
	let getCount = 0;
	const retry422Client = createGithubClient('tok', {
		sleepImpl: async () => {},
		fetchImpl: async (url, init) => {
			if (init.method === 'GET' && url.includes('/releases/tags/staged-core-v0.6.0')) {
				getCount++;
				return getCount === 1
					? makeJsonResponse(404, { message: 'Not Found' })
					: makeJsonResponse(200, { tag_name: 'staged-core-v0.6.0' });
			}
			if (init.method === 'GET' && url.includes('/git/ref/tags/staged-core-v0.6.0')) {
				return getCount === 1
					? makeJsonResponse(404, { message: 'Not Found' })
					: makeJsonResponse(200, { object: { type: 'tag', sha: 'tag-obj-sha' } });
			}
			if (init.method === 'GET' && url.includes('/git/tags/tag-obj-sha')) {
				return makeJsonResponse(200, { object: { type: 'commit', sha: 'expected-sha' } });
			}
			if (init.method === 'POST' && url.endsWith('/releases')) {
				return makeJsonResponse(422, {
					message: 'Validation Failed',
					errors: [{ field: 'tag_name', code: 'already_exists' }],
				});
			}
			throw new Error(`Unexpected: ${init.method} ${url}`);
		},
	});
	const res422 = await ensureGithubRelease(retry422Client, 'o', 'r', {
		tag: 'staged-core-v0.6.0',
		targetSha: 'expected-sha',
		title: 'staged-core: v0.6.0',
		body: 'notes',
		latest: false,
	});
	assert.equal(res422.created, false);
});

test('runReconcile verifies action-reported tags, resumes older incomplete merge on later push, and skips ordinary pushes', async () => {
	const dir = mkdtempSync(join(tmpdir(), 'rp-reconcile-'));
	try {
		const readerStub = {
			async getParents() {
				return ['prev-sha'];
			},
			async readFile(sha, path) {
				if (path.endsWith('Cargo.toml')) {
					return { status: 'found', content: `[package]\nversion = "${sha === 'merge-a' ? '0.6.0' : '0.5.0'}"\n` };
				}
				return { status: 'found', content: '# Changelog\n\n## [0.6.0](https://example.com)\n\n* feature\n' };
			},
		};

		// 1. Action reported BOTH releases -> runReconcile STILL verifies both tags point to targetSha!
		const verifiedTags = [];
		const actionSuccessClient = createGithubClient('tok', {
			sleepImpl: async () => {},
			fetchImpl: async (url) => {
				if (url.includes('/git/ref/tags/staged-core-v0.6.0')) {
					verifiedTags.push('staged-core-v0.6.0');
					return makeJsonResponse(200, { object: { type: 'commit', sha: 'merge-a' } });
				}
				if (url.includes('/git/ref/tags/staged-cli-v0.6.0')) {
					verifiedTags.push('staged-cli-v0.6.0');
					return makeJsonResponse(200, { object: { type: 'commit', sha: 'merge-a' } });
				}
				throw new Error(`Unexpected: ${url}`);
			},
		});
		await runReconcile({
			client: actionSuccessClient,
			commitReader: readerStub,
			owner: 'o',
			repo: 'r',
			sha: 'merge-a',
			baseBranch: 'main',
			packages: PACKAGES,
			outputPath: join(dir, 'out-action.txt'),
			rpOutputs: {
				coreReleased: true,
				cliReleased: true,
				coreVersion: '0.6.0',
				cliVersion: '0.6.0',
				coreSha: 'merge-a',
				cliSha: 'merge-a',
				cliTag: 'staged-cli-v0.6.0',
			},
		});
		assert.deepEqual(verifiedTags, ['staged-core-v0.6.0', 'staged-cli-v0.6.0']);

		// 2. Later push B reruns after partially tagging older merge A (core release missing, cli exists).
		let coreCreated = false;
		const laterPushClient = createGithubClient('tok', {
			sleepImpl: async () => {},
			fetchImpl: async (url, init) => {
				if (url.endsWith('/commits/push-b/pulls')) {
					return makeJsonResponse(200, [
						{ number: 45, merged_at: '2026-12-29T04:00:00Z', base: { ref: 'main' }, labels: [] },
					]);
				}
				if (url.includes('/pulls?state=closed')) {
					return makeJsonResponse(200, [
						{ number: 45, merged_at: '2026-12-29T04:00:00Z', merge_commit_sha: 'push-b', labels: [] },
						{
							number: 41,
							merged_at: '2026-12-29T03:00:00Z',
							merge_commit_sha: 'merge-a',
							labels: [{ name: TAGGED_LABEL }],
						},
					]);
				}
				if (init.method === 'GET' && url.includes('/releases/tags/staged-core-v0.6.0')) {
					return coreCreated
						? makeJsonResponse(200, { tag_name: 'staged-core-v0.6.0' })
						: makeJsonResponse(404, { message: 'Not Found' });
				}
				if (init.method === 'GET' && url.includes('/git/ref/tags/staged-core-v0.6.0')) {
					return coreCreated
						? makeJsonResponse(200, { object: { type: 'commit', sha: 'merge-a' } })
						: makeJsonResponse(404, { message: 'Not Found' });
				}
				if (init.method === 'POST' && url.endsWith('/releases')) {
					coreCreated = true;
					return makeJsonResponse(201, JSON.parse(init.body));
				}
				if (init.method === 'GET' && url.includes('/releases/tags/staged-cli-v0.6.0')) {
					return makeJsonResponse(200, { tag_name: 'staged-cli-v0.6.0' });
				}
				if (init.method === 'GET' && url.includes('/git/ref/tags/staged-cli-v0.6.0')) {
					return makeJsonResponse(200, { object: { type: 'commit', sha: 'merge-a' } });
				}
				throw new Error(`Unexpected: ${init.method} ${url}`);
			},
		});
		const planLater = await runReconcile({
			client: laterPushClient,
			commitReader: readerStub,
			owner: 'o',
			repo: 'r',
			sha: 'push-b',
			baseBranch: 'main',
			packages: PACKAGES,
			outputPath: join(dir, 'out-later.txt'),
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
		assert.equal(coreCreated, true);
		assert.equal(planLater.targetSha, 'merge-a');
		assert.equal(planLater.outputs.core_released, 'true');
		assert.equal(planLater.outputs.cli_released, 'true');

		// 3. Ordinary push C after merge A already has ALL releases -> emits empty outputs!
		const planOrdinary = await runReconcile({
			client: laterPushClient,
			commitReader: readerStub,
			owner: 'o',
			repo: 'r',
			sha: 'push-b',
			baseBranch: 'main',
			packages: PACKAGES,
			outputPath: join(dir, 'out-ordinary.txt'),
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
		assert.equal(planOrdinary.outputs.core_released, '');
		assert.equal(planOrdinary.outputs.cli_released, '');
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test('createGithubClient honors Retry-After within budget and stops immediately when Retry-After exceeds budget', async () => {
	// Exceeds budget (60s > 10s): makes 1 attempt, 0 sleeps, reports retry-after detail.
	const sleepsLong = [];
	let attemptsLong = 0;
	const longWaitClient = createGithubClient('tok', {
		maxRetryDelayMs: 10_000,
		sleepImpl: async (ms) => sleepsLong.push(ms),
		fetchImpl: async () => {
			attemptsLong++;
			return makeJsonResponse(429, { message: 'rate limited' }, { 'retry-after': '60' });
		},
	});
	const longRes = await longWaitClient.request('/repos/o/r/pulls');
	assert.equal(longRes.status, 429);
	assert.equal(attemptsLong, 1);
	assert.deepEqual(sleepsLong, []);
	assert.match(longRes.text, /retry-after=60s/);

	// Within budget (2s <= 10s): sleeps exact 2000ms and succeeds on retry.
	const sleepsShort = [];
	let attemptsShort = 0;
	const shortWaitClient = createGithubClient('tok', {
		maxRetryDelayMs: 10_000,
		sleepImpl: async (ms) => sleepsShort.push(ms),
		fetchImpl: async () => {
			attemptsShort++;
			return attemptsShort === 1
				? makeJsonResponse(429, { message: 'rate limited' }, { 'retry-after': '2' })
				: makeJsonResponse(200, { ok: true });
		},
	});
	const shortRes = await shortWaitClient.request('/repos/o/r/pulls');
	assert.equal(shortRes.ok, true);
	assert.equal(attemptsShort, 2);
	assert.deepEqual(sleepsShort, [2000]);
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
