// Guards Release Please against upstream multi-package PR-body parsing bugs
// (googleapis/release-please#2801 and #2884), handles overflow files, and
// reconciles or resumes linked workspace releases.
//
// Usage:
//   node .github/scripts/release-please-guard.mjs sanitize
//   node .github/scripts/release-please-guard.mjs reconcile

import { execFileSync } from 'node:child_process';
import { appendFileSync, readFileSync } from 'node:fs';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

export const PENDING_LABEL = 'autorelease: pending';
export const TAGGED_LABEL = 'autorelease: tagged';
export const MAX_ISSUE_BODY_SIZE = 65536;
export const OVERFLOW_MESSAGE =
	'This release is too large to preview in the pull request body. View the full release notes here:';
export const RELEASE_NOTES_FILENAME = 'release-notes.md';

const NOTES_DELIMITER = '---';
const DEFAULT_HEADER = ':robot: I have created a release *beep* *boop*';
const DEFAULT_FOOTER =
	'This PR was generated with [Release Please](https://github.com/googleapis/release-please). See [documentation](https://github.com/googleapis/release-please#release-please).';
const MAX_MERGED_PRS_TO_SCAN = 200;
const MAX_TAGGED_PRS_TO_SCAN_ON_RERUN = 10;
const MAX_ERROR_BODY_CHARS = 500;
const DEFAULT_MAX_RETRY_DELAY_MS = 30_000;

// Entities that node-html-parser's `decodeHTML` turns into `<` or `>` on the
// first parse (in `parseOverflow`), which would otherwise reopen raw HTML tags
// during Release Please's second parse (in `BaseStrategy.buildRelease`).
const HTML_ANGLE_ENTITY_RE =
	/&(?=(?:#0*(?:60|62)(?![0-9])|#[xX]0*3[cCeE](?![0-9A-Fa-f])|(?:lt|gt)(?:;|(?![A-Za-z0-9]))|(?:nvlt|nvgt);))/gi;

const RAW_DETAILS_TAG_RE = /<\/?details\b/i;
const SUMMARYLESS_DETAILS_RE = /<details\b(?![^>]*><summary>)/gi;
const OVERFLOW_MESSAGE_RE = new RegExp(`${escapeRegExp(OVERFLOW_MESSAGE)}\\s+(?<url>\\S+)`);

function encodeGitRefPath(refPath) {
	return refPath
		.split('/')
		.map((segment) => encodeURIComponent(segment))
		.join('/');
}

function escapeRegExp(value) {
	return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function truncateError(text) {
	const clean = String(text ?? '').trim();
	if (clean.length <= MAX_ERROR_BODY_CHARS) {
		return clean;
	}
	return `${clean.slice(0, MAX_ERROR_BODY_CHARS)}... [truncated]`;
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

export function readConfiguredPackages(configText) {
	const config = JSON.parse(configText);
	const packages = config?.packages ?? {};
	const result = [];
	for (const [pkgPath, pkg] of Object.entries(packages)) {
		if (pkg && typeof pkg.component === 'string' && pkg.component.length > 0) {
			result.push({ path: pkgPath, component: pkg.component });
		}
	}
	return result;
}

export function readConfiguredComponents(configText) {
	return readConfiguredPackages(configText).map((entry) => entry.component);
}

/**
 * Parses a Release Please overflow body pointer and confirms it references
 * `https://github.com/<owner>/<repo>/blob/<branch>/release-notes.md`.
 */
export function parseOverflowPointer(body, owner, repo) {
	if (!body) {
		return null;
	}
	const match = OVERFLOW_MESSAGE_RE.exec(body);
	if (!match?.groups?.url) {
		return null;
	}
	let parsed;
	try {
		parsed = new URL(match.groups.url);
	} catch {
		return null;
	}
	if (parsed.origin !== 'https://github.com') {
		return null;
	}
	const prefix = `/${owner}/${repo}/blob/`;
	const suffix = `/${RELEASE_NOTES_FILENAME}`;
	if (!parsed.pathname.startsWith(prefix) || !parsed.pathname.endsWith(suffix)) {
		return null;
	}
	const encodedBranch = parsed.pathname.slice(prefix.length, -suffix.length);
	if (!encodedBranch) {
		return null;
	}
	let branchName;
	try {
		branchName = decodeURIComponent(encodedBranch);
	} catch {
		return null;
	}
	return {
		branchName,
		url: match.groups.url,
	};
}

export function buildReleasePrBodyFromSections(
	sections,
	{ header = DEFAULT_HEADER, footer = DEFAULT_FOOTER } = {},
) {
	if (sections.length === 1 && !sections[0].component) {
		const content = sections[0].notes.replace(/<(?=\/?details\b)/gi, '&lt;');
		return `${header}\n${NOTES_DELIMITER}\n\n${content}\n\n${NOTES_DELIMITER}\n${footer}`;
	}
	const blocks = sections.map(({ component, version, notes }) => {
		const safeNotes = escapeForDoubleParse(notes.trim());
		return `<details><summary>${component}: ${version}</summary>\n\n${safeNotes}\n</details>`;
	});
	return `${header}\n${NOTES_DELIMITER}\n\n\n${blocks.join('\n\n')}\n\n${NOTES_DELIMITER}\n${footer}`;
}

/**
 * Scans `content` line by line outside Markdown code fences to locate top-level
 * Release Please `<details><summary>component: version</summary>` headers.
 */
function findComponentHeaders(content, components) {
	const componentPattern = components.map(escapeRegExp).join('|');
	const headerLineRe = new RegExp(
		`^<details><summary>(${componentPattern}):?\\s+(\\d+\\.\\d+\\.\\d+[^\\n<]*)</summary>$`,
	);
	const fenceRe = /^ {0,3}(`{3,}|~{3,})/;

	const matches = [];
	const lines = content.split('\n');
	let offset = 0;
	let openFenceChar = null;
	let openFenceLen = 0;

	for (let i = 0; i < lines.length; i++) {
		const line = lines[i];
		const lineLengthWithNewline = i + 1 < lines.length ? line.length + 1 : line.length;
		const fenceMatch = fenceRe.exec(line);
		if (fenceMatch) {
			const marker = fenceMatch[1];
			if (!openFenceChar) {
				openFenceChar = marker[0];
				openFenceLen = marker.length;
			} else if (marker[0] === openFenceChar && marker.length >= openFenceLen && line.trim() === marker) {
				openFenceChar = null;
				openFenceLen = 0;
			}
			offset += lineLengthWithNewline;
			continue;
		}
		if (!openFenceChar) {
			const match = headerLineRe.exec(line);
			if (match) {
				matches.push({
					index: offset,
					length: lineLengthWithNewline,
					headerTag: content.slice(offset, offset + lineLengthWithNewline),
					component: match[1],
					version: match[2],
				});
			}
		}
		offset += lineLengthWithNewline;
	}
	return matches;
}

/**
 * Fallback sanitizer for ambiguous open PRs: neutralizes every summary-less
 * `<details>` tag (and any `<details>` inside fenced code blocks) so
 * `findOpenReleasePullRequests()` never throws on `summaryNode?.textContent.match`.
 */
function sanitizeAmbiguousOpenContent(content) {
	const fenceRe = /^ {0,3}(`{3,}|~{3,})/;
	const lines = content.split('\n');
	let openFenceChar = null;
	let openFenceLen = 0;
	const out = [];

	for (const line of lines) {
		const fenceMatch = fenceRe.exec(line);
		if (fenceMatch) {
			const marker = fenceMatch[1];
			if (!openFenceChar) {
				openFenceChar = marker[0];
				openFenceLen = marker.length;
			} else if (marker[0] === openFenceChar && marker.length >= openFenceLen && line.trim() === marker) {
				openFenceChar = null;
				openFenceLen = 0;
			}
			out.push(line);
			continue;
		}
		if (openFenceChar) {
			out.push(line.replace(/<(?=\/?details\b)/gi, '&lt;'));
		} else {
			out.push(line.replace(SUMMARYLESS_DETAILS_RE, '&lt;details'));
		}
	}
	return out.join('\n');
}

function hasUnexpectedMarkup(text) {
	return text.trim().length > 0 && (text.includes('<') || HTML_ANGLE_ENTITY_RE.test(text));
}

/**
 * Sanitizes a Release Please pull request body before Release Please parses it.
 *
 * - `mode: 'merged'` escapes angle brackets and angle-decoding HTML entities inside each
 *   component `<details>` section so Release Please never drops a linked package across
 *   its two `PullRequestBody.parse()` passes. When `expectedVersions` is supplied, only
 *   exact `(component, version)` headers are accepted; ambiguous, missing, or malformed
 *   bodies (including unexpected markup in the prefix or between sections) are rebuilt
 *   deterministically from `fallbackSections` when provided.
 * - `mode: 'open'` escapes only raw `<details>`/`</details>` tags to prevent the
 *   summary-less `<details>` crash in `findOpenReleasePullRequests` while leaving
 *   unrelated Markdown angle brackets intact.
 */
export function sanitizeReleasePrBody(
	body,
	components,
	{ mode = 'merged', expectedVersions = null, fallbackSections = null } = {},
) {
	const normalizedBody = (body ?? '').replace(/\r\n/g, '\n');
	const expectedEntries = expectedVersions ? Object.entries(expectedVersions) : [];

	const rebuildFallback = (parts) => {
		if (!fallbackSections || fallbackSections.length === 0) {
			return null;
		}
		const rebuilt = buildReleasePrBodyFromSections(fallbackSections, {
			header: parts?.header || DEFAULT_HEADER,
			footer: parts?.footer || DEFAULT_FOOTER,
		});
		return {
			body: rebuilt,
			changed: rebuilt !== normalizedBody,
			sectionsChanged: fallbackSections.length,
			rebuilt: true,
		};
	};

	const fallbackOpenAmbiguous = (parts) => {
		const safeContent = sanitizeAmbiguousOpenContent(parts.content);
		const sanitizedBody = joinReleaseBody(parts, safeContent);
		return {
			body: sanitizedBody,
			changed: sanitizedBody !== normalizedBody,
			sectionsChanged: sanitizedBody !== normalizedBody ? 1 : 0,
			rebuilt: false,
		};
	};

	if (components.length === 0) {
		return { body: body ?? '', changed: false, sectionsChanged: 0, rebuilt: false };
	}

	const parts = splitReleaseBody(normalizedBody);
	if (!parts) {
		if (mode === 'merged') {
			const fallback = rebuildFallback(null);
			if (fallback) {
				return fallback;
			}
		}
		return { body: body ?? '', changed: false, sectionsChanged: 0, rebuilt: false };
	}

	const allHeaders = findComponentHeaders(parts.content, components);
	let headers = allHeaders;

	if (mode === 'merged' && expectedEntries.length > 0) {
		headers = allHeaders.filter((h) => expectedVersions[h.component] === h.version);
		const counts = new Map();
		for (const h of headers) {
			counts.set(h.component, (counts.get(h.component) ?? 0) + 1);
		}
		const expectedCountOk =
			headers.length === expectedEntries.length &&
			expectedEntries.every(([comp]) => counts.get(comp) === 1);
		if (!expectedCountOk) {
			const fallback = rebuildFallback(parts);
			if (fallback) {
				return fallback;
			}
			return { body: body ?? '', changed: false, sectionsChanged: 0, rebuilt: false };
		}
	} else {
		const seen = new Set();
		const deduped = [];
		let duplicate = false;
		for (const h of allHeaders) {
			if (seen.has(h.component)) {
				duplicate = true;
				break;
			}
			seen.add(h.component);
			deduped.push(h);
		}
		if (duplicate) {
			if (mode === 'merged') {
				const fallback = rebuildFallback(parts);
				if (fallback) {
					return fallback;
				}
				return { body: body ?? '', changed: false, sectionsChanged: 0, rebuilt: false };
			}
			return fallbackOpenAmbiguous(parts);
		}
		headers = deduped;
	}

	if (headers.length === 0) {
		if (mode === 'merged' && expectedEntries.length > 0) {
			const fallback = rebuildFallback(parts);
			if (fallback) {
				return fallback;
			}
		}
		// Single-release PR format (`extractSingleRelease` does not decode HTML entities).
		// Only neutralize raw `<details>`/`</details>` tags so `extractMultipleReleases`
		// does not misidentify them and crash.
		if (!RAW_DETAILS_TAG_RE.test(parts.content)) {
			return { body: body ?? '', changed: false, sectionsChanged: 0, rebuilt: false };
		}
		const sanitizedContent = parts.content.replace(/<(?=\/?details\b)/gi, '&lt;');
		const sanitizedBody = joinReleaseBody(parts, sanitizedContent);
		return {
			body: sanitizedBody,
			changed: sanitizedBody !== normalizedBody,
			sectionsChanged: sanitizedBody !== normalizedBody ? 1 : 0,
			rebuilt: false,
		};
	}

	const prefix = parts.content.slice(0, headers[0].index);
	if (hasUnexpectedMarkup(prefix)) {
		if (mode === 'merged') {
			const fallback = rebuildFallback(parts);
			if (fallback) {
				return fallback;
			}
		} else {
			return fallbackOpenAmbiguous(parts);
		}
	}

	let rebuilt = mode === 'merged' && hasUnexpectedMarkup(prefix) ? escapeForDoubleParse(prefix) : prefix;
	let sectionsChanged = rebuilt !== prefix ? 1 : 0;

	for (let i = 0; i < headers.length; i++) {
		const header = headers[i];
		const notesStart = header.index + header.length;
		const chunkEnd = i + 1 < headers.length ? headers[i + 1].index : parts.content.length;
		const chunk = parts.content.slice(notesStart, chunkEnd);
		const closeIndex = chunk.lastIndexOf('</details>');
		if (closeIndex === -1) {
			if (mode === 'merged') {
				const fallback = rebuildFallback(parts);
				if (fallback) {
					return fallback;
				}
				return { body: body ?? '', changed: false, sectionsChanged: 0, rebuilt: false };
			}
			return fallbackOpenAmbiguous(parts);
		}

		const notes = chunk.slice(0, closeIndex);
		const closeTag = '</details>';
		const trailing = chunk.slice(closeIndex + closeTag.length);
		if (hasUnexpectedMarkup(trailing)) {
			if (mode === 'merged') {
				const fallback = rebuildFallback(parts);
				if (fallback) {
					return fallback;
				}
			} else {
				return fallbackOpenAmbiguous(parts);
			}
		}

		let nextNotes = notes;
		const nextTrailing =
			mode === 'merged' && hasUnexpectedMarkup(trailing) ? escapeForDoubleParse(trailing) : trailing;

		if (mode === 'merged') {
			nextNotes = escapeForDoubleParse(notes);
		} else if (RAW_DETAILS_TAG_RE.test(notes)) {
			nextNotes = notes.replace(/<(?=\/?details\b)/gi, '&lt;');
		}

		if (nextNotes !== notes || nextTrailing !== trailing) {
			sectionsChanged++;
		}
		rebuilt += `${header.headerTag}${nextNotes}${closeTag}${nextTrailing}`;
	}

	if (sectionsChanged === 0) {
		return { body: body ?? '', changed: false, sectionsChanged: 0, rebuilt: false };
	}

	const sanitizedBody = joinReleaseBody(parts, rebuilt);
	return {
		body: sanitizedBody,
		changed: sanitizedBody !== normalizedBody,
		sectionsChanged,
		rebuilt: false,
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

function parseNextLink(linkHeader) {
	if (!linkHeader) {
		return null;
	}
	for (const part of linkHeader.split(',')) {
		const match = /<([^>]+)>;\s*rel="next"/.exec(part.trim());
		if (match) {
			return match[1];
		}
	}
	return null;
}

function computeRetryDelayMs(headers, attempt, nowMs) {
	const retryAfter = headers?.get?.('retry-after');
	if (retryAfter) {
		const seconds = Number.parseInt(retryAfter, 10);
		if (Number.isFinite(seconds) && seconds >= 0) {
			return { delayMs: seconds * 1000, explicit: true, detail: `retry-after=${seconds}s` };
		}
		const dateMs = Date.parse(retryAfter);
		if (Number.isFinite(dateMs)) {
			const deltaMs = Math.max(0, dateMs - nowMs);
			return { delayMs: deltaMs, explicit: true, detail: `retry-after=${retryAfter}` };
		}
	}
	const remaining = headers?.get?.('x-ratelimit-remaining');
	const reset = headers?.get?.('x-ratelimit-reset');
	if (remaining === '0' && reset) {
		const resetSeconds = Number.parseInt(reset, 10);
		if (Number.isFinite(resetSeconds)) {
			const deltaMs = Math.max(0, resetSeconds * 1000 - nowMs);
			return {
				delayMs: deltaMs,
				explicit: true,
				detail: `rate-limit-reset=${new Date(resetSeconds * 1000).toISOString()}`,
			};
		}
	}
	return { delayMs: 1000 * attempt, explicit: false, detail: `backoff=${attempt}s` };
}

export function createGithubClient(
	token,
	{
		fetchImpl = fetch,
		sleepImpl = sleep,
		nowImpl = Date.now,
		maxRetryDelayMs = DEFAULT_MAX_RETRY_DELAY_MS,
	} = {},
) {
	if (!token) {
		throw new Error('GH_TOKEN is required');
	}
	return {
		async request(pathOrUrl, { method = 'GET', body, retryOnFailure = method === 'GET' } = {}) {
			const url = pathOrUrl.startsWith('https://') ? pathOrUrl : `https://api.github.com${pathOrUrl}`;
			const maxAttempts = retryOnFailure ? 3 : 1;
			let lastError = null;

			for (let attempt = 1; attempt <= maxAttempts; attempt++) {
				try {
					const response = await fetchImpl(url, {
						method,
						headers: {
							Accept: 'application/vnd.github+json',
							Authorization: `Bearer ${token}`,
							'X-GitHub-Api-Version': '2022-11-28',
							...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
						},
						body: body !== undefined ? JSON.stringify(body) : undefined,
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
					const retryableStatus =
						response.status === 429 ||
						(response.status === 403 && response.headers?.get?.('x-ratelimit-remaining') === '0') ||
						response.status >= 500;
					if (retryableStatus && attempt < maxAttempts) {
						const retry = computeRetryDelayMs(response.headers, attempt, nowImpl());
						if (retry.delayMs <= maxRetryDelayMs) {
							await sleepImpl(retry.delayMs);
							continue;
						}
						// Do not sleep shorter than GitHub's requested wait or burn retries;
						// return immediately with retry metadata attached to the error text.
						const bounded = truncateError(text);
						return {
							status: response.status,
							ok: false,
							json,
							text: bounded ? `${bounded} (${retry.detail})` : retry.detail,
							headers: response.headers,
						};
					}
					return {
						status: response.status,
						ok: response.ok,
						json,
						text: truncateError(text),
						headers: response.headers,
					};
				} catch (error) {
					lastError = error;
					if (attempt < maxAttempts) {
						const delayMs = 1000 * attempt;
						if (delayMs <= maxRetryDelayMs) {
							await sleepImpl(delayMs);
							continue;
						}
					}
					throw error;
				}
			}
			throw lastError ?? new Error(`Request failed: ${method} ${url}`);
		},
	};
}

export function hasLabel(pr, labelName) {
	return Array.isArray(pr?.labels) && pr.labels.some((label) => label?.name === labelName);
}

/**
 * Paginates GitHub pull requests in descending update order to match Release Please's
 * `pullRequestIterator`. When `state === 'closed'`, counts merged PRs separately from
 * unmerged closed PRs up to `maxMerged`.
 */
export async function listPullRequestsPaginated(
	client,
	owner,
	repo,
	{ state, baseBranch, maxMerged = MAX_MERGED_PRS_TO_SCAN } = {},
) {
	const results = [];
	const seen = new Set();
	let mergedCount = 0;
	let nextUrl = `/repos/${owner}/${repo}/pulls?state=${encodeURIComponent(state)}&base=${encodeURIComponent(baseBranch)}&sort=updated&direction=desc&per_page=100`;

	while (nextUrl) {
		const res = await client.request(nextUrl);
		if (!res.ok) {
			throw new Error(`Failed to list ${state} PRs (${res.status}): ${res.text}`);
		}
		const page = Array.isArray(res.json) ? res.json : [];
		for (const pr of page) {
			if (seen.has(pr.number)) {
				continue;
			}
			seen.add(pr.number);
			if (state === 'closed') {
				if (!pr.merged_at) {
					continue;
				}
				results.push(pr);
				mergedCount++;
				if (mergedCount >= maxMerged) {
					return results;
				}
			} else {
				results.push(pr);
			}
		}
		if (page.length === 0) {
			break;
		}
		nextUrl = parseNextLink(res.headers?.get?.('link'));
	}

	return results;
}

function localCommitExists(sha, gitEnv) {
	try {
		execFileSync('git', ['cat-file', '-e', `${sha}^{commit}`], { stdio: 'ignore', env: gitEnv });
		return true;
	} catch {
		return false;
	}
}

/**
 * Reads parent SHAs directly from the raw commit object (`git cat-file -p`),
 * which preserves real `parent <sha>` headers even when `sha` sits on a shallow
 * clone boundary (unlike `git rev-list --parents`, which hides shallow parents).
 */
export function localReadCommitParents(sha, gitEnv) {
	const raw = execFileSync('git', ['cat-file', '-p', sha], {
		encoding: 'utf8',
		stdio: ['ignore', 'pipe', 'pipe'],
		env: gitEnv,
	});
	const parents = [];
	for (const line of raw.split('\n')) {
		if (line === '') {
			break;
		}
		if (line.startsWith('parent ')) {
			parents.push(line.slice('parent '.length).trim());
		}
	}
	return parents;
}

function localReadFileAtCommit(sha, filePath, gitEnv) {
	try {
		execFileSync('git', ['cat-file', '-e', `${sha}:${filePath}`], { stdio: 'ignore', env: gitEnv });
	} catch {
		return { status: 'missing' };
	}
	const content = execFileSync('git', ['show', `${sha}:${filePath}`], {
		encoding: 'utf8',
		stdio: ['ignore', 'pipe', 'pipe'],
		env: gitEnv,
	});
	return { status: 'found', content };
}

/**
 * Reads commit parent SHAs and files at a specific commit, using local Git only
 * when the exact commit object is present and falling back to the authenticated
 * GitHub Contents API otherwise. Distinguishes missing files on verified commits
 * from unreadable commits or failed API lookups.
 */
export function createCommitReader(client, owner, repo, { useLocalGit = true, gitEnv = process.env } = {}) {
	const parentsCache = new Map();

	async function getParents(sha) {
		if (parentsCache.has(sha)) {
			return parentsCache.get(sha);
		}
		if (useLocalGit && localCommitExists(sha, gitEnv)) {
			const parents = localReadCommitParents(sha, gitEnv);
			parentsCache.set(sha, parents);
			return parents;
		}
		const res = await client.request(`/repos/${owner}/${repo}/commits/${encodeURIComponent(sha)}`);
		if (!res.ok) {
			throw new Error(`Failed to inspect commit ${sha} (${res.status}): ${res.text}`);
		}
		const parents = Array.isArray(res.json?.parents) ? res.json.parents.map((p) => p.sha) : [];
		parentsCache.set(sha, parents);
		return parents;
	}

	async function readFile(sha, filePath) {
		if (useLocalGit && localCommitExists(sha, gitEnv)) {
			return localReadFileAtCommit(sha, filePath, gitEnv);
		}
		const encodedPath = filePath
			.split('/')
			.map((segment) => encodeURIComponent(segment))
			.join('/');
		const res = await client.request(
			`/repos/${owner}/${repo}/contents/${encodedPath}?ref=${encodeURIComponent(sha)}`,
		);
		if (res.status === 404) {
			// Confirm the commit itself exists and is readable before treating 404 as
			// an absent file (an unreadable or nonexistent commit throws here).
			await getParents(sha);
			return { status: 'missing' };
		}
		if (!res.ok) {
			throw new Error(`Failed to read ${filePath} at ${sha} (${res.status}): ${res.text}`);
		}
		if (res.json?.encoding !== 'base64' || typeof res.json?.content !== 'string') {
			throw new Error(`Unexpected Contents API payload for ${filePath} at ${sha}`);
		}
		return {
			status: 'found',
			content: Buffer.from(res.json.content, 'base64').toString('utf8'),
		};
	}

	return { getParents, readFile };
}

/**
 * Determines which configured workspace crates bumped their Cargo.toml version
 * in `commitSha` compared to its first parent, using verified commit history.
 */
export async function inspectBumpedCrates(commitReader, packages, commitSha) {
	const parents = await commitReader.getParents(commitSha);
	const parentSha = parents.length > 0 ? parents[0] : null;
	const versions = new Map();

	for (const pkg of packages) {
		const cargoPath = `${pkg.path}/Cargo.toml`;
		const currentFile = await commitReader.readFile(commitSha, cargoPath);
		if (currentFile.status !== 'found') {
			throw new Error(`Missing ${cargoPath} at commit ${commitSha}`);
		}
		const currentVersion = readCrateVersion(currentFile.content);
		if (!currentVersion) {
			throw new Error(`Could not parse [package].version from ${cargoPath} at ${commitSha}`);
		}

		let prevVersion = null;
		let bumped = false;
		if (!parentSha) {
			bumped = true;
		} else {
			const prevFile = await commitReader.readFile(parentSha, cargoPath);
			if (prevFile.status === 'missing') {
				bumped = true;
			} else {
				prevVersion = readCrateVersion(prevFile.content);
				if (!prevVersion) {
					throw new Error(`Could not parse [package].version from ${cargoPath} at ${parentSha}`);
				}
				bumped = currentVersion !== prevVersion;
			}
		}

		versions.set(pkg.component, {
			path: pkg.path,
			component: pkg.component,
			version: currentVersion,
			prevVersion,
			bumped,
		});
	}

	return { commitSha, parentSha, versions };
}

async function buildFallbackSectionsFromCommit(commitReader, bumpedList, commitSha) {
	const sections = [];
	for (const item of bumpedList) {
		const changelogPath = `${item.path}/CHANGELOG.md`;
		const file = await commitReader.readFile(commitSha, changelogPath);
		const notes =
			(file.status === 'found' && extractChangelogSection(file.content, item.version)) ||
			`## ${item.version}\n\nRelease \`${item.component}\` v${item.version}.`;
		sections.push({
			component: item.component,
			version: item.version,
			notes,
		});
	}
	return sections;
}

async function writeOverflowReleaseNotes(client, owner, repo, { branchName, baseBranch, content }) {
	const existing = await client.request(
		`/repos/${owner}/${repo}/contents/${RELEASE_NOTES_FILENAME}?ref=${encodeURIComponent(branchName)}`,
	);
	let existingSha = null;
	if (existing.ok) {
		existingSha = existing.json?.sha ?? null;
	} else if (existing.status === 404) {
		const branchRef = await client.request(
			`/repos/${owner}/${repo}/git/ref/heads/${encodeGitRefPath(branchName)}`,
		);
		if (branchRef.status === 404) {
			const baseRef = await client.request(
				`/repos/${owner}/${repo}/git/ref/heads/${encodeGitRefPath(baseBranch)}`,
			);
			if (!baseRef.ok || !baseRef.json?.object?.sha) {
				throw new Error(
					`Failed to resolve base branch ${baseBranch} (${baseRef.status}): ${baseRef.text}`,
				);
			}
			const createdRef = await client.request(`/repos/${owner}/${repo}/git/refs`, {
				method: 'POST',
				body: {
					ref: `refs/heads/${branchName}`,
					sha: baseRef.json.object.sha,
				},
			});
			if (!createdRef.ok && createdRef.status !== 422) {
				throw new Error(
					`Failed to create overflow branch ${branchName} (${createdRef.status}): ${createdRef.text}`,
				);
			}
		} else if (!branchRef.ok) {
			throw new Error(
				`Failed to inspect overflow branch ${branchName} (${branchRef.status}): ${branchRef.text}`,
			);
		}
	} else {
		throw new Error(
			`Failed to inspect ${RELEASE_NOTES_FILENAME} on ${branchName} (${existing.status}): ${existing.text}`,
		);
	}

	const put = await client.request(`/repos/${owner}/${repo}/contents/${RELEASE_NOTES_FILENAME}`, {
		method: 'PUT',
		body: {
			message: 'chore(release): sanitize release notes for Release Please',
			content: Buffer.from(content, 'utf8').toString('base64'),
			branch: branchName,
			...(existingSha ? { sha: existingSha } : {}),
		},
	});
	if (!put.ok) {
		throw new Error(
			`Failed to write ${RELEASE_NOTES_FILENAME} on ${branchName} (${put.status}): ${put.text}`,
		);
	}
	return `https://github.com/${owner}/${repo}/blob/${encodeGitRefPath(branchName)}/${RELEASE_NOTES_FILENAME}`;
}

export async function sanitizePullRequest(
	client,
	commitReader,
	owner,
	repo,
	pr,
	packages,
	{ mode, baseBranch },
) {
	const components = packages.map((pkg) => pkg.component);
	let fullPr = pr;
	if (typeof fullPr.body !== 'string' || fullPr.body.trim().length === 0) {
		const detail = await client.request(`/repos/${owner}/${repo}/pulls/${pr.number}`);
		if (!detail.ok) {
			throw new Error(`Failed to fetch PR #${pr.number} details (${detail.status}): ${detail.text}`);
		}
		fullPr = detail.json;
	}

	let expectedVersions = null;
	let fallbackSections = null;
	if (mode === 'merged' && fullPr.merge_commit_sha) {
		const inspected = await inspectBumpedCrates(commitReader, packages, fullPr.merge_commit_sha);
		const bumped = [...inspected.versions.values()].filter((v) => v.bumped);
		if (bumped.length > 0) {
			expectedVersions = Object.fromEntries(bumped.map((v) => [v.component, v.version]));
			fallbackSections = await buildFallbackSectionsFromCommit(
				commitReader,
				bumped,
				fullPr.merge_commit_sha,
			);
		}
	}

	const headRef = fullPr.head?.ref || `release-please--branches--${baseBranch}`;
	const expectedOverflowBranch = `${headRef}--release-notes`;

	const overflow = parseOverflowPointer(fullPr.body ?? '', owner, repo);
	if (overflow) {
		if (overflow.branchName !== expectedOverflowBranch) {
			// Never overwrite another branch's release-notes.md. On a merged release PR
			// with verified changelog sections, rebuild onto the PR's own body/branch.
			if (mode === 'merged' && fallbackSections && fallbackSections.length > 0) {
				const rebuiltBody = buildReleasePrBodyFromSections(fallbackSections);
				let bodyToPatch = rebuiltBody;
				let spilledToOverflow = false;
				if (bodyToPatch.length > MAX_ISSUE_BODY_SIZE) {
					const overflowUrl = await writeOverflowReleaseNotes(client, owner, repo, {
						branchName: expectedOverflowBranch,
						baseBranch,
						content: bodyToPatch,
					});
					bodyToPatch = `${OVERFLOW_MESSAGE} ${overflowUrl}`;
					spilledToOverflow = true;
				}
				const patch = await client.request(`/repos/${owner}/${repo}/pulls/${fullPr.number}`, {
					method: 'PATCH',
					body: { body: bodyToPatch },
				});
				if (!patch.ok) {
					throw new Error(`Failed to replace stale overflow pointer on PR #${fullPr.number} (${patch.status}): ${patch.text}`);
				}
				return {
					changed: true,
					overflow: spilledToOverflow,
					rebuilt: true,
					sectionsChanged: fallbackSections.length,
				};
			}
			throw new Error(
				`PR #${fullPr.number} overflow pointer references branch "${overflow.branchName}", expected "${expectedOverflowBranch}"`,
			);
		}

		const fileRes = await client.request(
			`/repos/${owner}/${repo}/contents/${RELEASE_NOTES_FILENAME}?ref=${encodeURIComponent(overflow.branchName)}`,
		);
		if (!fileRes.ok || fileRes.json?.encoding !== 'base64') {
			throw new Error(
				`Failed to read overflow ${RELEASE_NOTES_FILENAME} on ${overflow.branchName} (${fileRes.status}): ${fileRes.text}`,
			);
		}
		const rawNotes = Buffer.from(fileRes.json.content, 'base64').toString('utf8');
		const result = sanitizeReleasePrBody(rawNotes, components, {
			mode,
			expectedVersions,
			fallbackSections,
		});
		if (!result.changed) {
			return { changed: false, overflow: true, rebuilt: false, sectionsChanged: 0 };
		}
		const put = await client.request(`/repos/${owner}/${repo}/contents/${RELEASE_NOTES_FILENAME}`, {
			method: 'PUT',
			body: {
				message: 'chore(release): sanitize overflow release notes for Release Please',
				content: Buffer.from(result.body, 'utf8').toString('base64'),
				sha: fileRes.json.sha,
				branch: overflow.branchName,
			},
		});
		if (!put.ok) {
			throw new Error(
				`Failed to update overflow ${RELEASE_NOTES_FILENAME} on ${overflow.branchName} (${put.status}): ${put.text}`,
			);
		}
		return {
			changed: true,
			overflow: true,
			rebuilt: result.rebuilt,
			sectionsChanged: result.sectionsChanged,
		};
	}

	const result = sanitizeReleasePrBody(fullPr.body ?? '', components, {
		mode,
		expectedVersions,
		fallbackSections,
	});
	if (!result.changed) {
		return { changed: false, overflow: false, rebuilt: false, sectionsChanged: 0 };
	}

	let bodyToPatch = result.body;
	let spilledToOverflow = false;
	if (bodyToPatch.length > MAX_ISSUE_BODY_SIZE) {
		const overflowUrl = await writeOverflowReleaseNotes(client, owner, repo, {
			branchName: expectedOverflowBranch,
			baseBranch,
			content: bodyToPatch,
		});
		bodyToPatch = `${OVERFLOW_MESSAGE} ${overflowUrl}`;
		spilledToOverflow = true;
	}

	const patch = await client.request(`/repos/${owner}/${repo}/pulls/${fullPr.number}`, {
		method: 'PATCH',
		body: { body: bodyToPatch },
	});
	if (!patch.ok) {
		throw new Error(`Failed to sanitize PR #${fullPr.number} (${patch.status}): ${patch.text}`);
	}

	return {
		changed: true,
		overflow: spilledToOverflow,
		rebuilt: result.rebuilt,
		sectionsChanged: result.sectionsChanged,
	};
}

export async function runSanitize({
	client,
	commitReader,
	owner,
	repo,
	sha,
	baseBranch,
	packages,
} = {}) {
	const resolved = client
		? { client, commitReader, owner, repo, sha, baseBranch, packages }
		: (() => {
				const repoParts = splitRepo(process.env.GITHUB_REPOSITORY);
				const ghClient = createGithubClient(process.env.GH_TOKEN);
				const pkgs = readConfiguredPackages(readFileSync('release-please-config.json', 'utf8'));
				return {
					client: ghClient,
					commitReader: createCommitReader(ghClient, repoParts.owner, repoParts.repo),
					owner: repoParts.owner,
					repo: repoParts.repo,
					sha: process.env.GITHUB_SHA ?? '',
					baseBranch: process.env.GITHUB_REF_NAME || 'main',
					packages: pkgs,
				};
			})();

	if (resolved.packages.length === 0) {
		console.log('No configured Release Please components found; skipping sanitization.');
		return;
	}

	const mergedCandidates = new Map();
	if (resolved.sha) {
		const commitPrs = await resolved.client.request(
			`/repos/${resolved.owner}/${resolved.repo}/commits/${encodeURIComponent(resolved.sha)}/pulls`,
		);
		if (!commitPrs.ok) {
			throw new Error(
				`Failed to list PRs for commit ${resolved.sha} (${commitPrs.status}): ${commitPrs.text}`,
			);
		}
		for (const pr of commitPrs.json ?? []) {
			if (pr.merged_at && pr.base?.ref === resolved.baseBranch && hasLabel(pr, PENDING_LABEL)) {
				mergedCandidates.set(pr.number, pr);
			}
		}
	}

	const mergedPrs = await listPullRequestsPaginated(resolved.client, resolved.owner, resolved.repo, {
		state: 'closed',
		baseBranch: resolved.baseBranch,
		maxMerged: MAX_MERGED_PRS_TO_SCAN,
	});
	for (const pr of mergedPrs) {
		if (hasLabel(pr, PENDING_LABEL)) {
			mergedCandidates.set(pr.number, pr);
		}
	}

	const openPrs = await listPullRequestsPaginated(resolved.client, resolved.owner, resolved.repo, {
		state: 'open',
		baseBranch: resolved.baseBranch,
	});

	for (const pr of mergedCandidates.values()) {
		const outcome = await sanitizePullRequest(
			resolved.client,
			resolved.commitReader,
			resolved.owner,
			resolved.repo,
			pr,
			resolved.packages,
			{ mode: 'merged', baseBranch: resolved.baseBranch },
		);
		if (!outcome.changed) {
			console.log(`Merged pending release PR #${pr.number} is already safe for Release Please.`);
		} else {
			console.log(
				`Sanitized merged pending release PR #${pr.number} (${outcome.sectionsChanged} section(s), overflow=${outcome.overflow}, rebuilt=${outcome.rebuilt}).`,
			);
		}
	}

	for (const pr of openPrs) {
		if (!hasLabel(pr, PENDING_LABEL)) {
			continue;
		}
		const outcome = await sanitizePullRequest(
			resolved.client,
			resolved.commitReader,
			resolved.owner,
			resolved.repo,
			pr,
			resolved.packages,
			{ mode: 'open', baseBranch: resolved.baseBranch },
		);
		if (outcome.changed) {
			console.log(
				`Sanitized open pending release PR #${pr.number} (${outcome.sectionsChanged} section(s) with raw <details>, overflow=${outcome.overflow}).`,
			);
		}
	}
}

/**
 * Resolves a Git tag ref on GitHub (dereferencing annotated tags) and verifies
 * that it points to `expectedSha`.
 */
export async function verifyTagTarget(client, owner, repo, tag, expectedSha) {
	const refRes = await client.request(
		`/repos/${owner}/${repo}/git/ref/tags/${encodeGitRefPath(tag)}`,
	);
	if (!refRes.ok) {
		throw new Error(`Failed to resolve tag ${tag} (${refRes.status}): ${refRes.text}`);
	}
	let obj = refRes.json?.object;
	for (let hop = 0; hop < 4 && obj?.type === 'tag'; hop++) {
		const tagObj = await client.request(
			`/repos/${owner}/${repo}/git/tags/${encodeURIComponent(obj.sha)}`,
		);
		if (!tagObj.ok) {
			throw new Error(
				`Failed to dereference annotated tag ${tag} (${tagObj.status}): ${tagObj.text}`,
			);
		}
		obj = tagObj.json?.object;
	}
	if (obj?.type !== 'commit' || !obj?.sha) {
		throw new Error(`Tag ${tag} did not resolve to a commit object`);
	}
	if (obj.sha !== expectedSha) {
		throw new Error(`Tag ${tag} points to ${obj.sha}, expected ${expectedSha}`);
	}
	return obj.sha;
}

function isTagAlreadyExistsError(res) {
	if (res.status !== 422) {
		return false;
	}
	const errors = Array.isArray(res.json?.errors) ? res.json.errors : [];
	return errors.some((e) => e?.field === 'tag_name' && e?.code === 'already_exists');
}

export async function ensureGithubRelease(
	client,
	owner,
	repo,
	{ tag, targetSha, title, body, latest },
) {
	const existing = await client.request(
		`/repos/${owner}/${repo}/releases/tags/${encodeURIComponent(tag)}`,
	);
	if (existing.ok) {
		await verifyTagTarget(client, owner, repo, tag, targetSha);
		console.log(`Verified existing GitHub release ${tag} at ${targetSha}.`);
		return { created: false };
	}
	if (existing.status !== 404) {
		throw new Error(`Failed to inspect release ${tag} (${existing.status}): ${existing.text}`);
	}

	// GitHub ignores `target_commitish` when a Git tag already exists without a
	// release. Verify any pre-existing tag points to targetSha before POSTing.
	const preExistingTag = await client.request(
		`/repos/${owner}/${repo}/git/ref/tags/${encodeGitRefPath(tag)}`,
	);
	if (preExistingTag.ok) {
		await verifyTagTarget(client, owner, repo, tag, targetSha);
	} else if (preExistingTag.status !== 404) {
		throw new Error(
			`Failed to inspect existing tag ref ${tag} (${preExistingTag.status}): ${preExistingTag.text}`,
		);
	}

	let postRes = null;
	let postError = null;
	try {
		postRes = await client.request(`/repos/${owner}/${repo}/releases`, {
			method: 'POST',
			retryOnFailure: false,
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
	} catch (error) {
		postError = error;
	}

	if (postRes?.ok) {
		await verifyTagTarget(client, owner, repo, tag, targetSha);
		console.log(`Created reconciled GitHub release ${tag} at ${targetSha}.`);
		return { created: true };
	}

	// On duplicate tag_name (422 already_exists) or an ambiguous 5xx/network failure
	// where the server may have created the release before dropping the response,
	// re-read the release and verify the tag resolves to targetSha.
	const shouldRecheck = postError !== null || isTagAlreadyExistsError(postRes) || postRes.status >= 500;
	if (shouldRecheck) {
		const recheck = await client.request(
			`/repos/${owner}/${repo}/releases/tags/${encodeURIComponent(tag)}`,
		);
		if (recheck.ok) {
			await verifyTagTarget(client, owner, repo, tag, targetSha);
			console.log(`Confirmed GitHub release ${tag} at ${targetSha} after retry.`);
			return { created: false };
		}
	}

	if (postError) {
		throw postError;
	}
	throw new Error(`Failed to create missing release ${tag} (${postRes.status}): ${postRes.text}`);
}

/**
 * Computes which linked crate releases must be verified or created and the final
 * `release-please` job outputs. Requires verified version-bump evidence.
 */
export function planReconciliation({
	coreReleased,
	cliReleased,
	coreVersion,
	cliVersion,
	coreSha,
	cliSha,
	cliTag,
	resumedReleaseSha = '',
	bumpedCrates = null,
}) {
	if (!coreReleased && !cliReleased && !resumedReleaseSha) {
		return {
			targetSha: '',
			ensureReleases: [],
			verifyTags: [],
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

	const targetSha = coreSha || cliSha || resumedReleaseSha;
	if (!targetSha) {
		throw new Error('Missing release commit SHA from Release Please outputs');
	}

	const ensureReleases = [];
	const verifyTags = [];
	let nextCoreReleased = coreReleased;
	let nextCliReleased = cliReleased;
	let nextCoreVersion = coreVersion;
	let nextCliVersion = cliVersion;
	let nextCoreSha = coreSha;
	let nextCliSha = cliSha;
	let nextCliTag = cliTag;

	const coreInfo = bumpedCrates?.get('staged-core');
	const cliInfo = bumpedCrates?.get('staged-cli');

	if (!coreReleased && coreInfo?.bumped) {
		ensureReleases.push({
			crate: 'staged-core',
			tag: `staged-core-v${coreInfo.version}`,
			title: `staged-core: v${coreInfo.version}`,
			version: coreInfo.version,
			changelogPath: `${coreInfo.path}/CHANGELOG.md`,
			latest: false,
		});
		nextCoreReleased = true;
		nextCoreVersion = coreInfo.version;
		nextCoreSha = targetSha;
	} else if (coreReleased && coreVersion) {
		verifyTags.push(`staged-core-v${coreVersion}`);
	}

	if (!cliReleased && cliInfo?.bumped) {
		const tag = `staged-cli-v${cliInfo.version}`;
		ensureReleases.push({
			crate: 'staged-cli',
			tag,
			title: `staged-cli: v${cliInfo.version}`,
			version: cliInfo.version,
			changelogPath: `${cliInfo.path}/CHANGELOG.md`,
			latest: true,
		});
		nextCliReleased = true;
		nextCliVersion = cliInfo.version;
		nextCliSha = targetSha;
		nextCliTag = tag;
	} else if (cliReleased && (cliTag || cliVersion)) {
		verifyTags.push(cliTag || `staged-cli-v${cliVersion}`);
	}

	return {
		targetSha,
		ensureReleases,
		verifyTags,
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

function writeOutputs(outputPath, values) {
	const lines = Object.entries(values).map(([key, value]) => `${key}=${value ?? ''}\n`);
	appendFileSync(outputPath, lines.join(''));
}

async function hasAnyMissingBumpedRelease(client, owner, repo, versions) {
	for (const info of versions.values()) {
		if (!info.bumped) {
			continue;
		}
		const tag = `${info.component}-v${info.version}`;
		const res = await client.request(
			`/repos/${owner}/${repo}/releases/tags/${encodeURIComponent(tag)}`,
		);
		if (res.status === 404) {
			return true;
		}
		if (!res.ok) {
			throw new Error(`Failed to inspect release ${tag} (${res.status}): ${res.text}`);
		}
	}
	return false;
}

export async function runReconcile({
	client,
	commitReader,
	owner,
	repo,
	sha,
	baseBranch,
	packages,
	outputPath,
	rpOutputs,
} = {}) {
	const resolved = client
		? { client, commitReader, owner, repo, sha, baseBranch, packages, outputPath, rpOutputs }
		: (() => {
				const repoParts = splitRepo(process.env.GITHUB_REPOSITORY);
				const ghClient = createGithubClient(process.env.GH_TOKEN);
				const pkgs = readConfiguredPackages(readFileSync('release-please-config.json', 'utf8'));
				if (!process.env.GITHUB_OUTPUT) {
					throw new Error('GITHUB_OUTPUT is required');
				}
				return {
					client: ghClient,
					commitReader: createCommitReader(ghClient, repoParts.owner, repoParts.repo),
					owner: repoParts.owner,
					repo: repoParts.repo,
					sha: process.env.GITHUB_SHA ?? '',
					baseBranch: process.env.GITHUB_REF_NAME || 'main',
					packages: pkgs,
					outputPath: process.env.GITHUB_OUTPUT,
					rpOutputs: {
						coreReleased: process.env.RP_CORE_RELEASED === 'true',
						cliReleased: process.env.RP_CLI_RELEASED === 'true',
						coreVersion: process.env.RP_CORE_VERSION ?? '',
						cliVersion: process.env.RP_CLI_VERSION ?? '',
						coreSha: process.env.RP_CORE_SHA ?? '',
						cliSha: process.env.RP_CLI_SHA ?? '',
						cliTag: process.env.RP_CLI_TAG ?? '',
					},
				};
			})();

	const { coreReleased, cliReleased, coreVersion, cliVersion, coreSha, cliSha, cliTag } =
		resolved.rpOutputs;

	let resumedReleaseSha = '';
	let bumpedCrates = null;

	if (!coreReleased && !cliReleased) {
		// Recovery path for reruns after Release Please already swapped
		// `autorelease: pending` to `autorelease: tagged` on a prior attempt:
		//   1. If GITHUB_SHA itself is a tagged release merge commit, resume it.
		//   2. Otherwise, check the most recent merged `autorelease: tagged` release PR
		//      on `baseBranch`: only resume it when at least one of its bumped crates is
		//      still missing a GitHub release (keeps ordinary pushes ineligible while
		//      allowing a later push B that partially tagged older merge A to resume A).
		if (resolved.sha) {
			const commitPrs = await resolved.client.request(
				`/repos/${resolved.owner}/${resolved.repo}/commits/${encodeURIComponent(resolved.sha)}/pulls`,
			);
			if (!commitPrs.ok) {
				throw new Error(
					`Failed to inspect PRs for commit ${resolved.sha} (${commitPrs.status}): ${commitPrs.text}`,
				);
			}
			const directTaggedPr = (commitPrs.json ?? []).find(
				(pr) => pr.merged_at && pr.base?.ref === resolved.baseBranch && hasLabel(pr, TAGGED_LABEL),
			);
			if (directTaggedPr) {
				const inspected = await inspectBumpedCrates(
					resolved.commitReader,
					resolved.packages,
					resolved.sha,
				);
				if ([...inspected.versions.values()].some((v) => v.bumped)) {
					resumedReleaseSha = resolved.sha;
					bumpedCrates = inspected.versions;
					console.log(
						`Resuming release reconciliation for tagged release PR #${directTaggedPr.number} at ${resolved.sha}.`,
					);
				}
			} else {
				const recentMerged = await listPullRequestsPaginated(
					resolved.client,
					resolved.owner,
					resolved.repo,
					{
						state: 'closed',
						baseBranch: resolved.baseBranch,
						maxMerged: MAX_TAGGED_PRS_TO_SCAN_ON_RERUN,
					},
				);
				const latestTaggedPr = recentMerged.find((pr) => pr.merge_commit_sha && hasLabel(pr, TAGGED_LABEL));
				if (latestTaggedPr) {
					const inspected = await inspectBumpedCrates(
						resolved.commitReader,
						resolved.packages,
						latestTaggedPr.merge_commit_sha,
					);
					const anyBumped = [...inspected.versions.values()].some((v) => v.bumped);
					if (
						anyBumped &&
						(await hasAnyMissingBumpedRelease(
							resolved.client,
							resolved.owner,
							resolved.repo,
							inspected.versions,
						))
					) {
						resumedReleaseSha = latestTaggedPr.merge_commit_sha;
						bumpedCrates = inspected.versions;
						console.log(
							`Resuming incomplete tagged release PR #${latestTaggedPr.number} at ${resumedReleaseSha} from push ${resolved.sha}.`,
						);
					}
				}
			}
		}
	} else if (coreReleased !== cliReleased) {
		const targetSha = coreSha || cliSha;
		if (targetSha) {
			const inspected = await inspectBumpedCrates(resolved.commitReader, resolved.packages, targetSha);
			bumpedCrates = inspected.versions;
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
		resumedReleaseSha,
		bumpedCrates,
	});

	for (const tag of plan.verifyTags) {
		await verifyTagTarget(resolved.client, resolved.owner, resolved.repo, tag, plan.targetSha);
	}

	for (const item of plan.ensureReleases) {
		if (!resumedReleaseSha) {
			console.warn(
				`::warning::Release Please skipped ${item.tag} at ${plan.targetSha}; reconciling release from ${item.changelogPath}.`,
			);
		}
		const changelogFile = await resolved.commitReader.readFile(plan.targetSha, item.changelogPath);
		const notes =
			(changelogFile.status === 'found' &&
				extractChangelogSection(changelogFile.content, item.version)) ||
			`## ${item.version}\n\nReconciled release for \`${item.crate}\` v${item.version}.`;
		await ensureGithubRelease(resolved.client, resolved.owner, resolved.repo, {
			tag: item.tag,
			targetSha: plan.targetSha,
			title: item.title,
			body: notes,
			latest: item.latest,
		});
	}

	writeOutputs(resolved.outputPath, plan.outputs);
	return plan;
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
