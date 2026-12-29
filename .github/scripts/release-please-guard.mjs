// Guards Release Please against upstream multi-package PR-body parsing bugs
// (googleapis/release-please#2801 and #2884) and reconciles linked crate releases.
//
// Usage:
//   node .github/scripts/release-please-guard.mjs sanitize
//   node .github/scripts/release-please-guard.mjs reconcile

import { execFileSync } from 'node:child_process';
import { appendFileSync, readFileSync } from 'node:fs';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

const PENDING_LABEL = 'autorelease: pending';
const NOTES_DELIMITER = '---';

// Entities that node-html-parser's `decodeHTML` turns into `<` or `>` on the
// first parse (in `parseOverflow`), which would otherwise reopen raw HTML tags
// during Release Please's second parse (in `BaseStrategy.buildRelease`).
const HTML_ANGLE_ENTITY_RE =
	/&(?=(?:#0*(?:60|62)(?![0-9])|#[xX]0*3[cCeE](?![0-9A-Fa-f])|(?:lt|gt)(?:;|(?![A-Za-z0-9]))|(?:nvlt|nvgt);))/gi;

const RAW_DETAILS_TAG_RE = /<\/?details\b/i;

function escapeRegExp(value) {
	return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

/**
 * Escapes angle brackets and angle-decoding HTML entities so the notes survive
 * Release Please's two consecutive `PullRequestBody.parse()` passes:
 *   1. `FilePullRequestOverflowHandler.parseOverflow` -> `decodeHTML` once
 *   2. `BaseStrategy.buildRelease` -> `decodeHTML` again
 *
 * Idempotent: running this function twice produces the same output.
 */
export function escapeForDoubleParse(notes) {
	return notes
		.replace(HTML_ANGLE_ENTITY_RE, '&amp;')
		.replaceAll('<', '&amp;lt;')
		.replaceAll('>', '&amp;gt;');
}

export function splitReleaseBody(body) {
	const normalized = body.trim().replace(/\r\n/g, '\n');
	const lines = normalized.split('\n');
	const first = lines.indexOf(NOTES_DELIMITER);
	if (first === -1) {
		return null;
	}
	const last = lines.lastIndexOf(NOTES_DELIMITER);
	if (last === first) {
		return {
			header: lines.slice(0, first).join('\n'),
			content: lines.slice(first + 1).join('\n'),
			footer: '',
			hasClosingDelimiter: false,
		};
	}
	return {
		header: lines.slice(0, first).join('\n'),
		content: lines.slice(first + 1, last).join('\n'),
		footer: lines.slice(last + 1).join('\n'),
		hasClosingDelimiter: true,
	};
}

function joinReleaseBody(parts, content) {
	if (!parts.hasClosingDelimiter) {
		return `${parts.header}\n${NOTES_DELIMITER}\n${content}`;
	}
	return `${parts.header}\n${NOTES_DELIMITER}\n${content}\n${NOTES_DELIMITER}\n${parts.footer}`;
}

export function readConfiguredComponents(configText) {
	const config = JSON.parse(configText);
	const packages = config?.packages ?? {};
	const components = [];
	for (const pkg of Object.values(packages)) {
		if (pkg && typeof pkg.component === 'string' && pkg.component.length > 0) {
			components.push(pkg.component);
		}
	}
	return components;
}

/**
 * Sanitizes a Release Please pull request body in place before Release Please parses it.
 *
 * - `mode: 'merged'` escapes every angle bracket and angle-decoding entity inside each
 *   component `<details>` section so Release Please never drops a linked package on merge.
 * - `mode: 'open'` only escapes sections that contain a raw `<details>` or `</details>`
 *   tag, preventing the summary-less `<details>` crash in `findOpenReleasePullRequests`
 *   while keeping open PR previews clean Markdown.
 */
export function sanitizeReleasePrBody(body, components, { mode = 'merged' } = {}) {
	if (!body || components.length === 0) {
		return { body, changed: false, sectionsChanged: 0 };
	}

	const parts = splitReleaseBody(body);
	if (!parts) {
		return { body, changed: false, sectionsChanged: 0 };
	}

	const componentPattern = components.map(escapeRegExp).join('|');
	const headerRe = new RegExp(
		`^<details><summary>(${componentPattern}):?\\s+\\d+\\.\\d+\\.\\d+[^\\n<]*</summary>\\n`,
		'gm',
	);

	// Match each configured component at most once so a commit quoting an earlier
	// `<details><summary>...</summary>` line cannot split a real section.
	const matches = [];
	const seen = new Set();
	for (const match of parts.content.matchAll(headerRe)) {
		const component = match[1];
		if (!seen.has(component)) {
			seen.add(component);
			matches.push(match);
		}
	}

	if (matches.length === 0) {
		// Single-release PR format (`extractSingleRelease` does not decode HTML entities).
		// Only neutralize raw `<details>`/`</details>` tags so `extractMultipleReleases`
		// does not misidentify them and crash.
		if (!RAW_DETAILS_TAG_RE.test(parts.content)) {
			return { body, changed: false, sectionsChanged: 0 };
		}
		const sanitizedContent = parts.content.replace(/<(?=\/?details\b)/gi, '&lt;');
		const sanitizedBody = joinReleaseBody(parts, sanitizedContent);
		return {
			body: sanitizedBody,
			changed: sanitizedBody !== body,
			sectionsChanged: sanitizedBody !== body ? 1 : 0,
		};
	}

	let rebuilt = parts.content.slice(0, matches[0].index);
	let sectionsChanged = 0;

	for (let i = 0; i < matches.length; i++) {
		const match = matches[i];
		const headerTag = match[0];
		const notesStart = match.index + headerTag.length;
		const chunkEnd = i + 1 < matches.length ? matches[i + 1].index : parts.content.length;
		const chunk = parts.content.slice(notesStart, chunkEnd);
		const closeIndex = chunk.lastIndexOf('</details>');
		if (closeIndex === -1) {
			return { body, changed: false, sectionsChanged: 0 };
		}

		const notes = chunk.slice(0, closeIndex);
		const suffix = chunk.slice(closeIndex);
		let nextNotes = notes;

		if (mode === 'merged') {
			nextNotes = escapeForDoubleParse(notes);
		} else if (RAW_DETAILS_TAG_RE.test(notes)) {
			nextNotes = escapeForDoubleParse(notes);
		}

		if (nextNotes !== notes) {
			sectionsChanged++;
		}
		rebuilt += `${headerTag}${nextNotes}${suffix}`;
	}

	if (sectionsChanged === 0) {
		return { body, changed: false, sectionsChanged: 0 };
	}

	const sanitizedBody = joinReleaseBody(parts, rebuilt);
	return {
		body: sanitizedBody,
		changed: sanitizedBody !== body,
		sectionsChanged,
	};
}

export function readCrateVersion(cargoToml) {
	let inPackage = false;
	for (const rawLine of cargoToml.replace(/\r\n/g, '\n').split('\n')) {
		const line = rawLine.trim();
		if (line.startsWith('[')) {
			inPackage = line === '[package]';
			continue;
		}
		if (!inPackage) {
			continue;
		}
		const match = /^version\s*=\s*"([^"]+)"/.exec(line);
		if (match) {
			return match[1];
		}
	}
	return null;
}

export function extractChangelogSection(changelog, version) {
	const escaped = escapeRegExp(version);
	const lines = changelog.replace(/\r\n/g, '\n').split('\n');
	const headingRe = new RegExp(`^## (?:\\[${escaped}\\]|${escaped})(?:\\([^)]*\\))?(?:\\s|$)`);
	const start = lines.findIndex((line) => headingRe.test(line));
	if (start === -1) {
		return null;
	}
	let end = lines.length;
	for (let i = start + 1; i < lines.length; i++) {
		if (lines[i].startsWith('## ')) {
			end = i;
			break;
		}
	}
	return lines.slice(start, end).join('\n').trim();
}

function splitRepo(repository) {
	const [owner, repo] = (repository ?? '').split('/');
	if (!owner || !repo) {
		throw new Error(`Invalid GITHUB_REPOSITORY: ${repository ?? '<empty>'}`);
	}
	return { owner, repo };
}

async function githubRequest(token, path, { method = 'GET', body } = {}) {
	const response = await fetch(`https://api.github.com${path}`, {
		method,
		headers: {
			Accept: 'application/vnd.github+json',
			Authorization: `Bearer ${token}`,
			'X-GitHub-Api-Version': '2022-11-28',
			...(body ? { 'Content-Type': 'application/json' } : {}),
		},
		body: body ? JSON.stringify(body) : undefined,
	});
	const text = await response.text();
	let json = null;
	if (text) {
		try {
			json = JSON.parse(text);
		} catch {
			json = null;
		}
	}
	return { status: response.status, ok: response.ok, json, text };
}

async function waitForGraphqlPrBody(token, owner, repo, number, expectedBody) {
	const normalizedExpected = expectedBody.replace(/\r\n/g, '\n');
	const query = `
		query($owner: String!, $repo: String!, $number: Int!) {
			repository(owner: $owner, name: $repo) {
				pullRequest(number: $number) {
					body
				}
			}
		}
	`;
	for (let attempt = 1; attempt <= 4; attempt++) {
		const res = await githubRequest(token, '/graphql', {
			method: 'POST',
			body: { query, variables: { owner, repo, number } },
		});
		const observed = res.json?.data?.repository?.pullRequest?.body;
		if (res.ok && typeof observed === 'string' && observed.replace(/\r\n/g, '\n') === normalizedExpected) {
			return;
		}
		if (attempt < 4) {
			await sleep(1000);
		}
	}
	console.warn(
		`::warning::GraphQL read-back for PR #${number} did not match immediately after REST PATCH; continuing.`,
	);
}

function hasPendingLabel(pr) {
	return Array.isArray(pr?.labels) && pr.labels.some((label) => label?.name === PENDING_LABEL);
}

async function runSanitize() {
	const token = process.env.GH_TOKEN;
	const { owner, repo } = splitRepo(process.env.GITHUB_REPOSITORY);
	const sha = process.env.GITHUB_SHA ?? '';
	const baseBranch = process.env.GITHUB_REF_NAME || 'main';
	if (!token) {
		throw new Error('GH_TOKEN is required');
	}

	const components = readConfiguredComponents(readFileSync('release-please-config.json', 'utf8'));
	if (components.length === 0) {
		console.log('No configured Release Please components found; skipping sanitization.');
		return;
	}

	const mergedCandidates = new Map();
	if (sha) {
		const commitPrs = await githubRequest(token, `/repos/${owner}/${repo}/commits/${sha}/pulls`);
		if (!commitPrs.ok) {
			throw new Error(`Failed to list PRs for commit ${sha} (${commitPrs.status}): ${commitPrs.text}`);
		}
		for (const pr of commitPrs.json ?? []) {
			if (pr.merged_at && pr.base?.ref === baseBranch && hasPendingLabel(pr)) {
				mergedCandidates.set(pr.number, pr);
			}
		}
	}

	const closedPrs = await githubRequest(
		token,
		`/repos/${owner}/${repo}/pulls?state=closed&base=${encodeURIComponent(baseBranch)}&sort=updated&direction=desc&per_page=30`,
	);
	if (!closedPrs.ok) {
		throw new Error(`Failed to list closed PRs (${closedPrs.status}): ${closedPrs.text}`);
	}
	for (const pr of closedPrs.json ?? []) {
		if (pr.merged_at && hasPendingLabel(pr)) {
			mergedCandidates.set(pr.number, pr);
		}
	}

	const openPrs = await githubRequest(
		token,
		`/repos/${owner}/${repo}/pulls?state=open&base=${encodeURIComponent(baseBranch)}&per_page=30`,
	);
	if (!openPrs.ok) {
		throw new Error(`Failed to list open PRs (${openPrs.status}): ${openPrs.text}`);
	}

	for (const pr of mergedCandidates.values()) {
		const result = sanitizeReleasePrBody(pr.body ?? '', components, { mode: 'merged' });
		if (!result.changed) {
			console.log(`Merged pending release PR #${pr.number} is already safe for Release Please.`);
			continue;
		}
		const patch = await githubRequest(token, `/repos/${owner}/${repo}/pulls/${pr.number}`, {
			method: 'PATCH',
			body: { body: result.body },
		});
		if (!patch.ok) {
			throw new Error(`Failed to sanitize merged PR #${pr.number} (${patch.status}): ${patch.text}`);
		}
		await waitForGraphqlPrBody(token, owner, repo, pr.number, result.body);
		console.log(
			`Sanitized merged pending release PR #${pr.number} (${result.sectionsChanged} section(s)).`,
		);
	}

	for (const pr of openPrs.json ?? []) {
		if (!hasPendingLabel(pr)) {
			continue;
		}
		const result = sanitizeReleasePrBody(pr.body ?? '', components, { mode: 'open' });
		if (!result.changed) {
			continue;
		}
		const patch = await githubRequest(token, `/repos/${owner}/${repo}/pulls/${pr.number}`, {
			method: 'PATCH',
			body: { body: result.body },
		});
		if (!patch.ok) {
			throw new Error(`Failed to sanitize open PR #${pr.number} (${patch.status}): ${patch.text}`);
		}
		await waitForGraphqlPrBody(token, owner, repo, pr.number, result.body);
		console.log(
			`Sanitized open pending release PR #${pr.number} (${result.sectionsChanged} section(s) with raw <details>).`,
		);
	}
}

function gitShowOptional(spec) {
	try {
		return execFileSync('git', ['show', spec], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
	} catch {
		return null;
	}
}

function ensureCommitAndParent(sha) {
	try {
		execFileSync('git', ['cat-file', '-e', `${sha}^{commit}`], { stdio: 'ignore' });
		execFileSync('git', ['cat-file', '-e', `${sha}^^{commit}`], { stdio: 'ignore' });
	} catch {
		try {
			execFileSync('git', ['fetch', '--no-tags', '--depth=2', 'origin', sha], { stdio: 'inherit' });
		} catch {
			// Shallow or root commits may not have a parent; callers handle null parent files.
		}
	}
}

async function ensureGithubRelease(token, owner, repo, { tag, targetSha, title, body, latest }) {
	const existing = await githubRequest(
		token,
		`/repos/${owner}/${repo}/releases/tags/${encodeURIComponent(tag)}`,
	);
	if (existing.ok) {
		console.log(`GitHub release ${tag} already exists.`);
		return;
	}
	if (existing.status !== 404) {
		throw new Error(`Failed to inspect release ${tag} (${existing.status}): ${existing.text}`);
	}
	const created = await githubRequest(token, `/repos/${owner}/${repo}/releases`, {
		method: 'POST',
		body: {
			tag_name: tag,
			target_commitish: targetSha,
			name: title,
			body,
			draft: false,
			prerelease: false,
			make_latest: latest ? 'true' : 'false',
		},
	});
	if (!created.ok) {
		throw new Error(`Failed to create missing release ${tag} (${created.status}): ${created.text}`);
	}
	console.log(`Created reconciled GitHub release ${tag} at ${targetSha}.`);
}

function writeOutputs(outputPath, values) {
	const lines = Object.entries(values).map(([key, value]) => `${key}=${value ?? ''}\n`);
	appendFileSync(outputPath, lines.join(''));
}

/**
 * Computes which linked crate releases (if any) were missed by Release Please
 * even though the release commit bumped their Cargo.toml version.
 */
export function planReconciliation({
	coreReleased,
	cliReleased,
	coreVersion,
	cliVersion,
	coreSha,
	cliSha,
	cliTag,
	manifestCoreVersion,
	prevCoreVersion,
	manifestCliVersion,
	prevCliVersion,
}) {
	if (!coreReleased && !cliReleased) {
		return {
			targetSha: '',
			missing: [],
			outputs: {
				core_released: '',
				cli_released: '',
				core_version: '',
				cli_version: '',
				core_sha: '',
				cli_sha: '',
				cli_tag: '',
			},
		};
	}

	if (coreReleased && cliReleased && (!coreSha || !cliSha || coreSha !== cliSha)) {
		throw new Error(
			`Released packages point to different commits (core=${coreSha || '<empty>'}, cli=${cliSha || '<empty>'})`,
		);
	}

	const targetSha = coreSha || cliSha;
	if (!targetSha) {
		throw new Error('Missing release commit SHA from Release Please outputs');
	}

	const missing = [];
	let nextCoreReleased = coreReleased;
	let nextCliReleased = cliReleased;
	let nextCoreVersion = coreVersion;
	let nextCliVersion = cliVersion;
	let nextCoreSha = coreSha;
	let nextCliSha = cliSha;
	let nextCliTag = cliTag;

	if (cliReleased && !coreReleased && manifestCoreVersion && manifestCoreVersion !== prevCoreVersion) {
		missing.push({
			crate: 'staged-core',
			tag: `staged-core-v${manifestCoreVersion}`,
			title: `staged-core: v${manifestCoreVersion}`,
			version: manifestCoreVersion,
			changelogPath: 'crates/staged-core/CHANGELOG.md',
			latest: false,
		});
		nextCoreReleased = true;
		nextCoreVersion = manifestCoreVersion;
		nextCoreSha = targetSha;
	}

	if (coreReleased && !cliReleased && manifestCliVersion && manifestCliVersion !== prevCliVersion) {
		const tag = `staged-cli-v${manifestCliVersion}`;
		missing.push({
			crate: 'staged-cli',
			tag,
			title: `staged-cli: v${manifestCliVersion}`,
			version: manifestCliVersion,
			changelogPath: 'crates/staged-cli/CHANGELOG.md',
			latest: true,
		});
		nextCliReleased = true;
		nextCliVersion = manifestCliVersion;
		nextCliSha = targetSha;
		nextCliTag = tag;
	}

	return {
		targetSha,
		missing,
		outputs: {
			core_released: nextCoreReleased ? 'true' : '',
			cli_released: nextCliReleased ? 'true' : '',
			core_version: nextCoreVersion,
			cli_version: nextCliVersion,
			core_sha: nextCoreSha,
			cli_sha: nextCliSha,
			cli_tag: nextCliTag,
		},
	};
}

async function runReconcile() {
	const token = process.env.GH_TOKEN;
	const { owner, repo } = splitRepo(process.env.GITHUB_REPOSITORY);
	const outputPath = process.env.GITHUB_OUTPUT;
	if (!token) {
		throw new Error('GH_TOKEN is required');
	}
	if (!outputPath) {
		throw new Error('GITHUB_OUTPUT is required');
	}

	const coreReleased = process.env.RP_CORE_RELEASED === 'true';
	const cliReleased = process.env.RP_CLI_RELEASED === 'true';
	const coreVersion = process.env.RP_CORE_VERSION ?? '';
	const cliVersion = process.env.RP_CLI_VERSION ?? '';
	const coreSha = process.env.RP_CORE_SHA ?? '';
	const cliSha = process.env.RP_CLI_SHA ?? '';
	const cliTag = process.env.RP_CLI_TAG ?? '';

	let manifestCoreVersion = null;
	let prevCoreVersion = null;
	let manifestCliVersion = null;
	let prevCliVersion = null;

	if (coreReleased !== cliReleased) {
		const targetSha = coreSha || cliSha;
		if (targetSha) {
			ensureCommitAndParent(targetSha);
			const coreToml = gitShowOptional(`${targetSha}:crates/staged-core/Cargo.toml`);
			const prevCoreToml = gitShowOptional(`${targetSha}^:crates/staged-core/Cargo.toml`);
			const cliToml = gitShowOptional(`${targetSha}:crates/staged-cli/Cargo.toml`);
			const prevCliToml = gitShowOptional(`${targetSha}^:crates/staged-cli/Cargo.toml`);

			manifestCoreVersion = coreToml ? readCrateVersion(coreToml) : null;
			prevCoreVersion = prevCoreToml ? readCrateVersion(prevCoreToml) : null;
			manifestCliVersion = cliToml ? readCrateVersion(cliToml) : null;
			prevCliVersion = prevCliToml ? readCrateVersion(prevCliToml) : null;
		}
	}

	const plan = planReconciliation({
		coreReleased,
		cliReleased,
		coreVersion,
		cliVersion,
		coreSha,
		cliSha,
		cliTag,
		manifestCoreVersion,
		prevCoreVersion,
		manifestCliVersion,
		prevCliVersion,
	});

	for (const item of plan.missing) {
		console.warn(
			`::warning::Release Please skipped ${item.tag} at ${plan.targetSha}; reconciling release from ${item.changelogPath}.`,
		);
		const changelog = gitShowOptional(`${plan.targetSha}:${item.changelogPath}`) ?? '';
		const notes =
			extractChangelogSection(changelog, item.version) ??
			`## ${item.version}\n\nReconciled release for \`${item.crate}\` v${item.version}.`;
		await ensureGithubRelease(token, owner, repo, {
			tag: item.tag,
			targetSha: plan.targetSha,
			title: item.title,
			body: notes,
			latest: item.latest,
		});
	}

	writeOutputs(outputPath, plan.outputs);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
	const command = process.argv[2];
	if (command === 'sanitize') {
		await runSanitize();
	} else if (command === 'reconcile') {
		await runReconcile();
	} else {
		console.error('Usage: node .github/scripts/release-please-guard.mjs <sanitize|reconcile>');
		process.exit(1);
	}
}
