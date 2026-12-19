/**
 * Smart multi-agent discovery, zero-ID fuzzy targeting, and clean TUI reply extraction.
 *
 * Designed so coding harnesses (OpenCode, Codex, Claude Code, Grok Build, AGY) can
 * discover and message peer agents across tabs/workspaces with zero prior target IDs,
 * automatic self-exclusion, clear disambiguation, and noise-free response diffs.
 */

import { resolvePaneTarget } from './pty-raw.mjs'

const HARNESS_ALIASES = new Map([
	['codex', 'codex'],
	['openai', 'codex'],
	['opencode', 'opencode'],
	['open-code', 'opencode'],
	['oc', 'opencode'],
	['claude', 'claude'],
	['claude-code', 'claude'],
	['claudecode', 'claude'],
	['grok', 'grok'],
	['grok-build', 'grok'],
	['grokbuild', 'grok'],
	['xai', 'grok'],
	['agy', 'agy'],
	['antigravity', 'agy'],
	['gemini', 'gemini'],
	['gemini-cli', 'gemini'],
	['sh', 'sh'],
	['shell', 'sh'],
	['bash', 'sh'],
	['zsh', 'sh'],
	['terminal', 'sh']
])

const CODING_HARNESSES = new Set(['opencode', 'codex', 'claude', 'grok', 'agy', 'gemini'])

export function normalizeHarnessAlias(raw) {
	const s = String(raw || '')
		.trim()
		.toLowerCase()
		.replace(/^@+/, '')
	return HARNESS_ALIASES.get(s) || null
}

export function isCodingHarness(program) {
	return CODING_HARNESSES.has(String(program || '').trim().toLowerCase())
}

function levenshteinBounded(a, b, maxDist = 2) {
	if (Math.abs(a.length - b.length) > maxDist) return maxDist + 1
	const cols = b.length + 1
	let prev2 = null
	let prev = new Array(cols)
	for (let j = 0; j < cols; j++) prev[j] = j
	for (let i = 1; i <= a.length; i++) {
		const curr = new Array(cols)
		curr[0] = i
		let rowMin = i
		for (let j = 1; j <= b.length; j++) {
			const cost = a[i - 1] === b[j - 1] ? 0 : 1
			let best = Math.min(prev[j] + 1, curr[j - 1] + 1, prev[j - 1] + cost)
			// Damerau transposition: adjacent swapped characters ("reveiwer" <-> "reviewer") count as 1 edit
			if (prev2 && i > 1 && j > 1 && a[i - 1] === b[j - 2] && a[i - 2] === b[j - 1]) {
				best = Math.min(best, prev2[j - 2] + 1)
			}
			curr[j] = best
			if (best < rowMin) rowMin = best
		}
		if (rowMin > maxDist) return maxDist + 1
		prev2 = prev
		prev = curr
	}
	return prev[b.length]
}

/**
 * Fast, ranked fuzzy matcher for agent/pane names, tabs, harnesses, and workspaces.
 * Returns a score `> 0` on match (`1000` = exact, `850` = prefix, `740` = word-prefix,
 * `620` = substring, `500` = multi-token/subsequence/acronym, `400` = typo-tolerant edit distance).
 */
export function fuzzyScore(rawQuery, rawCandidate) {
	const q = String(rawQuery || '').trim().toLowerCase()
	const c = String(rawCandidate || '').trim().toLowerCase()
	if (!q || !c) return 0
	if (q === c) return 1000
	if (c.startsWith(q)) return 850 - Math.min(60, c.length - q.length)

	const words = c.split(/[\s/_.:-]+/).filter(Boolean)
	if (words.some((w) => w.startsWith(q))) return 760 - Math.min(50, c.length - q.length)

	const subIdx = c.indexOf(q)
	if (subIdx !== -1) return 650 - Math.min(80, subIdx * 2)

	// Multi-token query ("auth rev" -> "Auth Reviewer")
	const qTokens = q.split(/[\s/_.:-]+/).filter(Boolean)
	if (qTokens.length > 1) {
		let matchedAll = true
		let sum = 0
		for (const tok of qTokens) {
			const s = fuzzyScore(tok, c)
			if (s <= 0) {
				matchedAll = false
				break
			}
			sum += s
		}
		if (matchedAll) return Math.round((sum / qTokens.length) * 0.88)
	}

	// Ordered subsequence / acronym match ("ar" -> "Auth Reviewer", "frd" -> "Fleet 3 Reviewer Deploy")
	if (q.length >= 2) {
		const qCompact = q.replace(/\s+/g, '')
		let qi = 0
		let boundaryHits = 0
		let prevMatched = false
		let consecutive = 0
		for (let ci = 0; ci < c.length && qi < qCompact.length; ci++) {
			if (c[ci] === qCompact[qi]) {
				const atBoundary = ci === 0 || /[\s/_.:-]/.test(c[ci - 1])
				if (atBoundary) boundaryHits++
				if (prevMatched) consecutive++
				prevMatched = true
				qi++
			} else {
				prevMatched = false
			}
		}
		if (qi === qCompact.length) {
			const density = qCompact.length / Math.max(1, c.length)
			return Math.round(460 + boundaryHits * 25 + consecutive * 14 + density * 45)
		}
	}

	// Typo-tolerant edit distance against full string or individual words
	if (q.length >= 3) {
		const maxDist = q.length >= 6 ? 2 : 1
		const fullDist = levenshteinBounded(q, c, maxDist)
		if (fullDist <= maxDist) return 440 - fullDist * 45
		for (const w of words) {
			if (w.length < 3) continue
			const d = levenshteinBounded(q, w, maxDist)
			if (d <= maxDist) return 420 - d * 45
		}
	}

	return 0
}

/**
 * Compute the best fuzzy match score for a roster pane across its permanent custom `name`,
 * tab name, harness, workspace, target, and cwd (weighting custom `name` highest!).
 */
export function fuzzyScorePane(item, rawQuery) {
	const q = String(rawQuery || '').trim().replace(/^@+/, '')
	if (!q) return 1
	const alias = normalizeHarnessAlias(q)
	const candidates = [
		{ text: item.name || '', weight: 1.2 },
		{ text: item.display_name || '', weight: 1.1 },
		{ text: item.tab_name || '', weight: 1.0 },
		{ text: item.target || '', weight: 0.98 },
		{ text: item.seat_id || '', weight: 0.95 },
		{ text: item.harness || '', weight: 0.92 },
		{ text: item.workspace_name || '', weight: 0.85 },
		{ text: item.cwd || '', weight: 0.65 }
	]
	let best = 0
	if (alias && item.harness === alias) {
		best = 920
	}
	for (const { text, weight } of candidates) {
		if (!text) continue
		const s = fuzzyScore(q, text) * weight
		if (s > best) best = s
	}
	return Math.round(best)
}

function isStructuralTarget(q) {
	return (
		/^m[a-z0-9]+:w[a-z0-9]+:t[a-z0-9]+:p[a-z0-9]+$/i.test(q) ||
		/^w[a-z0-9]+:t[a-z0-9]+:p[a-z0-9]+$/i.test(q) ||
		/^w[a-z0-9]+:p[a-z0-9]+$/i.test(q) ||
		/^\d+:\d+:\d+$/.test(q) ||
		/^pane-[a-z0-9]+$/i.test(q) ||
		/^p[a-z0-9]+$/i.test(q)
	)
}

/**
 * Flatten session panes into an agent-first roster with caller identity marked.
 */
export function buildAgentRoster(
	doc,
	{ callerSeatId = null, agentStatus = null, getInbox = null, getSeatPid = null, machine = null, machineCode = null } = {}
) {
	const items = []
	const workspaces = doc?.workspaces || []
	for (let wi = 0; wi < workspaces.length; wi++) {
		const ws = workspaces[wi]
		const tabs = ws.tabs || []
		for (let ti = 0; ti < tabs.length; ti++) {
			const tab = tabs[ti]
			const panes = tab.panes || []
			for (let pi = 0; pi < panes.length; pi++) {
				const pane = panes[pi]
				const liveProg = String(pane.live_program || pane.program || 'sh').toLowerCase()
				const st = pane.agent_status || agentStatus?.get(pane.seat_id) || { state: 'idle' }
				const inboxMsgs = getInbox ? getInbox(pane.seat_id) : []
				const customName = String(pane.name || '').trim()
				const displayName = customName || (isCodingHarness(liveProg) ? liveProg : tab.name || liveProg)
				const target = `${ws.id}:${tab.id}:${pane.id}`
				const prefix = machineCode || machine
				items.push({
					target,
					// Immutable `m<id>:w<id>:t<id>:p<id>` address (locked across moves & reorders)
					address: prefix ? `${prefix}:${target}` : target,
					host_address: machine ? `${machine}:${target}` : target,
					machine: machine || null,
					machine_code: machineCode || null,
					position: `${wi + 1}:${ti + 1}:${pi + 1}`,
					workspace_id: ws.id,
					workspace_name: ws.name || ws.id,
					tab_id: tab.id,
					tab_name: tab.name || tab.id,
					pane_id: pane.id,
					seat_id: pane.seat_id,
					name: customName,
					display_name: displayName,
					program: pane.program || 'sh',
					harness: liveProg,
					live_program: liveProg,
					is_agent: isCodingHarness(liveProg),
					is_self: Boolean(callerSeatId && pane.seat_id === callerSeatId),
					state: st.state || 'idle',
					status_message: st.message || null,
					cwd: pane.cwd || ws.cwd || '',
					pid: pane.pid || (getSeatPid ? getSeatPid(pane.seat_id) : null) || null,
					inbox_count: Array.isArray(inboxMsgs) ? inboxMsgs.length : 0
				})
			}
		}
	}
	// Coding harnesses first (with non-self peers ahead of self), plain shells after
	items.sort((a, b) => {
		if (a.is_agent !== b.is_agent) return a.is_agent ? -1 : 1
		if (a.is_self !== b.is_self) return a.is_self ? 1 : -1
		return 0
	})
	return items
}

function formatCandidateList(candidates) {
	return candidates
		.map(
			(c) =>
				`${c.address || c.target} (${c.name ? `name="${c.name}", ` : ''}${c.harness}, tab="${c.tab_name}", ws="${c.workspace_name}", ${c.state})`
		)
		.join('; ')
}

/**
 * Smart zero-ID target resolver:
 * - Supports exact targets (`w1:t2:p4`, `1:2:1`, `w1:p4`, `pane-4`)
 * - Supports natural harness/tab/workspace selectors (`codex`, `opencode`, `claude`, `grok`, `agy`, `chat`, `@codex`)
 * - Supports special selectors: `self`/`me`/`current`, `other`/`peer`, `last`/`sender`
 * - Automatically excludes `callerSeatId` on non-exact selectors so an agent never talks to itself
 * - Returns clear candidate disambiguation when multiple peers match
 */
export function resolveSmartAgentTarget(
	doc,
	rawQuery,
	{ callerSeatId = null, lastSenderSeatId = null, agentStatus = null, allowSelf = false, machine = null } = {}
) {
	const raw = String(rawQuery || '').trim()
	if (!raw) {
		return { resolved: null, error: 'target is required (e.g. codex, opencode, other, last, or w1:t1:p1)' }
	}
	const q = raw.replace(/^@+/, '').trim()
	const lower = q.toLowerCase()
	const roster = buildAgentRoster(doc, { callerSeatId, agentStatus, machine })
	const caller = callerSeatId ? roster.find((p) => p.seat_id === callerSeatId) || null : null

	// 1. Self keywords
	if (lower === 'self' || lower === 'me' || lower === 'current' || lower === '--current') {
		if (!caller) {
			return { resolved: null, error: 'could not identify calling pane (not running inside a Lattice pane)' }
		}
		return { resolved: caller }
	}

	// 2. Last sender keyword (for instant reply-back)
	if (lower === 'last' || lower === 'sender' || lower === 'reply') {
		if (!lastSenderSeatId) {
			return { resolved: null, error: 'no previous sender found in your inbox — pass an explicit agent or target' }
		}
		const sender = roster.find((p) => p.seat_id === lastSenderSeatId)
		if (!sender) {
			return { resolved: null, error: `last sender (${lastSenderSeatId}) is no longer open` }
		}
		return { resolved: sender }
	}

	// 3. Exact structural targets always resolve directly (even to self)
	if (isStructuralTarget(q)) {
		const exact = resolvePaneTarget(doc, q)
		if (!exact) return { resolved: null, error: `unknown pane target: ${raw}` }
		const hit = roster.find((p) => p.seat_id === exact.seat_id) || exact
		return { resolved: hit }
	}

	// Helper to pick best unique candidate, preferring same workspace before reporting ambiguity
	const pickUnique = (matches, label) => {
		if (matches.length === 0) return null
		if (matches.length === 1) return { resolved: matches[0] }
		if (caller) {
			const sameWs = matches.filter((m) => m.workspace_id === caller.workspace_id)
			if (sameWs.length === 1) return { resolved: sameWs[0] }
		}
		// Prefer idle/done agent over busy if one is clearly ready? No — explicit disambiguation avoids misrouting!
		return {
			resolved: null,
			ambiguous: true,
			candidates: matches,
			error: `multiple agents match "${label}": ${formatCandidateList(matches)} — specify a target like ${matches[0].address || matches[0].target}`
		}
	}

	const pool = allowSelf || !callerSeatId ? roster : roster.filter((p) => p.seat_id !== callerSeatId)

	// 4. Special `other` / `peer` selector: any other live coding harness
	if (lower === 'other' || lower === 'peer' || lower === 'agent') {
		const peerAgents = pool.filter((p) => p.is_agent)
		if (peerAgents.length === 0) {
			const allAgents = roster.filter((p) => p.is_agent)
			return {
				resolved: null,
				error:
					allAgents.length > 0
						? 'no other coding agent found besides yourself (open another agent tab first with `lattice agent open codex`)'
						: 'no coding agents are currently running (open one with `lattice agent open codex`)'
			}
		}
		return pickUnique(peerAgents, lower)
	}

	// 4.5 Exact permanent custom pane name match (highest priority after explicit IDs/keywords!)
	const exactPaneName = pool.filter((p) => p.name && p.name.toLowerCase() === lower)
	if (exactPaneName.length > 0) {
		const picked = pickUnique(exactPaneName, raw)
		if (picked) return picked
	}

	// 5. Harness alias match (`codex`, `opencode`, `claude`, `grok`, `agy`, `gemini`, `sh`)
	const alias = normalizeHarnessAlias(lower)
	if (alias) {
		const byHarness = pool.filter((p) => p.harness === alias || p.program.toLowerCase() === alias)
		const picked = pickUnique(byHarness, raw)
		if (picked) return picked
		// If caller asked for their own harness name and no *other* instance exists, give a crystal-clear hint
		if (caller && caller.harness === alias) {
			const others = pool.filter((p) => p.is_agent)
			const hint =
				others.length > 0
					? ` Other live agents: ${formatCandidateList(others)}`
					: ''
			return {
				resolved: null,
				error: `no other "${alias}" agent found (you are the only ${alias} pane: ${caller.target}).${hint}`
			}
		}
	}

	// 6. Exact tab name match (case-insensitive, excluding self)
	const exactTab = pool.filter((p) => p.tab_name.toLowerCase() === lower)
	if (exactTab.length > 0) {
		const picked = pickUnique(exactTab, raw)
		if (picked) return picked
	}

	// 7. Exact workspace name match (preferring coding agents inside it)
	const exactWs = pool.filter((p) => p.workspace_name.toLowerCase() === lower || p.workspace_id.toLowerCase() === lower)
	if (exactWs.length > 0) {
		const wsAgents = exactWs.filter((p) => p.is_agent)
		const picked = pickUnique(wsAgents.length > 0 ? wsAgents : exactWs, raw)
		if (picked) return picked
	}

	// 8a. Substring match on permanent custom pane label (`pane.name`) first — highest partial-name priority!
	const subPaneName = pool.filter((p) => p.name && p.name.toLowerCase().includes(lower))
	if (subPaneName.length > 0) {
		const subAgents = subPaneName.filter((p) => p.is_agent)
		const picked = pickUnique(subAgents.length > 0 ? subAgents : subPaneName, raw)
		if (picked) return picked
	}

	// 8b. Substring match on tab name or harness
	const subTabOrHarness = pool.filter(
		(p) => p.tab_name.toLowerCase().includes(lower) || p.harness.includes(lower)
	)
	if (subTabOrHarness.length > 0) {
		const subAgents = subTabOrHarness.filter((p) => p.is_agent)
		const picked = pickUnique(subAgents.length > 0 ? subAgents : subTabOrHarness, raw)
		if (picked) return picked
	}

	// 8c. Substring match on workspace name or cwd (coding agents preferred)
	const subWsOrCwd = pool.filter(
		(p) => p.workspace_name.toLowerCase().includes(lower) || p.cwd.toLowerCase().includes(lower)
	)
	if (subWsOrCwd.length > 0) {
		const subAgents = subWsOrCwd.filter((p) => p.is_agent)
		const picked = pickUnique(subAgents.length > 0 ? subAgents : subWsOrCwd, raw)
		if (picked) return picked
	}

	// 8.5 Ranked fuzzy match (handles acronyms, multi-word partials, and typos like "reveiwer" -> "Auth Reviewer")
	const fuzzyScored = pool
		.map((p) => ({ item: p, score: fuzzyScorePane(p, q) }))
		.filter((x) => x.score >= 360)
		.sort((a, b) => {
			if (b.score !== a.score) return b.score - a.score
			if (a.item.is_agent !== b.item.is_agent) return a.item.is_agent ? -1 : 1
			return 0
		})
	if (fuzzyScored.length > 0) {
		const topScore = fuzzyScored[0].score
		// If the top match clearly wins (by >= 60 points) or is unique, pick it immediately!
		const topTier = fuzzyScored.filter((x) => x.score >= topScore - 40).map((x) => x.item)
		const picked = pickUnique(topTier, raw)
		if (picked) return picked
	}

	// 9. Final fallback to structural/legacy resolver (if allowSelf or unique match)
	const fallback = resolvePaneTarget(doc, q)
	if (fallback && (allowSelf || fallback.seat_id !== callerSeatId)) {
		const hit = roster.find((p) => p.seat_id === fallback.seat_id) || fallback
		return { resolved: hit }
	}

	const available = pool.filter((p) => p.is_agent)
	const availText =
		available.length > 0
			? ` Available agents: ${formatCandidateList(available)}`
			: pool.length > 0
				? ` Available panes: ${formatCandidateList(pool.slice(0, 6))}`
				: ''
	return { resolved: null, error: `no agent or pane matching "${raw}".${availText}` }
}

// Per-harness TUI chrome patterns stripped when extracting clean assistant replies
const GLOBAL_CHROME_RE = [
	/^[\s╭╮╰╯─━│┃┌┐└┘├┤┬┴┼═║╹╻▀▄█▌▐░▒▓▁▂▃▄▅▆▇]+$/,
	/^[\s╰╭─━]+.*(?:Grok|Claude|Codex|OpenCode|AGY|Gemini|always-approve|auto-approve|Fast|shortcuts).*[\s─━╯╮]+$/i,
	/ctrl\+p\s+commands/i,
	/ctrl\+x:shortcuts/i,
	/\?\s+for\s+shortcuts/i,
	/esc\s+to\s+(?:interrupt|cancel)/i,
	/\besc\s+interrupt\b/i,
	/ctrl\+\.:shortcuts/i,
	/tab:scrollback/i,
	/shift\+tab\s+agents/i,
	/ask\s+(?:codex|anything|claude|opencode)/i,
	/^\s*◆\s*Thought\s+for\s+[\d.]+[smh]/i,
	/^\s*(?:build|plan)\s*[·•]\s+.*\btok\/s\b/i,
	/^\s*(?:build|plan)\s*[·•]\s+.*(?:opencode|claude|codex|gpt|gemini|grok|sonnet|opus|haiku|savant)/i,
	/^\s*\d+(?:\.\d+)?k?\s*\(\d+%\)\s*[·•]/i,
	/^\s*[▸•·]?\s*worked\s+for\s+[\d.]+[smh]/i,
	/^\s*└\s*tip:/i,
	/^\s*[•·⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]\s*(?:working|thinking|running|searching|planning)\b/i,
	/^\s*›\s*$/,
	/^\s*❯\s*$/,
	/^\s*\/\s*$/,
	/^\s*›\s*for\s+agents/i,
	/^\s*←\s*for\s+agents/i,
	/^\s*local\s+\^x\s+b\s+cycle/i,
	/^\s*⚠?\s*\d+\s+warning/i,
	/^\s*⊙\s*\d+\s+mcp\b/i,
	/^\s*gpt-[\w.-]+.*(?:·|left|high|medium|low|xhigh)/i,
	/^\s*context\s*$/i,
	/^\s*[\d,]+\s+tokens\s*$/i,
	/^\s*\d+%\s+used\s*$/i,
	/^\s*[\d.]+%\s+cached?\s*$/i,
	/^\s*▼\s*(?:mcp|lsp|todo|modified)/i,
	/^\s*[•·]\s+\S+\s+(?:connected|error|disabled)\s*$/i,
	/^\s*press\s+ctrl\+b\s+to\s+move\s+running\s+work/i,
	/^\s*jump\s+to\s+latest\s*[↓▾]?$/i,
	/^\s*[+⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]\s*\d+\s+(?:commands?|tools?)(?:,\s*\d+\s+(?:commands?|tools?))?\s*$/i,
	/^\s*running\s+(?:skill|command)[….]*$/i,
	/^[\s■⬝▪▫⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]+$/,
	/^\s*↓\s*\d+\s+shells?\b/i,
	/^\s*\d+\.\d+\.\d+\s*$/,
	/^\s*[•·]\s+.*(?:\s+[•·]\s+.+){2,}/
]

function cleanLineForReply(line, program = '') {
	let s = String(line || '').replace(/\r/g, '')
	// Strip OpenCode's right-hand sidebar panel when split across wide terminals (separated by 8+ spaces)
	if (program === 'opencode') {
		const sidebarSplit = s.match(/^(.+?)\s{8,}(?:Context|Greeting|MCP|LSP|Todo|Modified|▼\s*MCP|•\s+\S+\s+(?:Connected|Error)|\d[\d,]*\s+tokens|\d+%\s+used|[\d.]+%\s+cached|\/)\b.*$/i)
		if (sidebarSplit) {
			s = sidebarSplit[1]
		}
	}
	// Trim outer TUI quote/bar border markers (`┃ `, `│ `) and right-aligned timestamps (`     3:37 AM`)
	s = s
		.replace(/^\s*[┃│]\s?/, '')
		.replace(/\s*[┃│]\s*$/, '')
		.replace(/\s{6,}\d{1,2}:\d{2}\s*(?:AM|PM)\s*$/i, '')
		.trimEnd()
	return s
}

function isChromeLine(trimmed, program = '') {
	if (!trimmed) return true
	for (const re of GLOBAL_CHROME_RE) {
		if (re.test(trimmed)) return true
	}
	if (program === 'codex' && /^\s*gpt-[\w.-]+.*(?:left|high|medium|low|xhigh)/i.test(trimmed)) return true
	if (program === 'opencode' && /^\s*\d+\.?\d*k?\s*\(\d+%\)/i.test(trimmed)) return true
	if (program === 'sh' && /^\s*[$#%❯>]\s*$/.test(trimmed)) return true
	return false
}

/**
 * Extract the clean, noise-free assistant reply by diffing `afterLines` against `beforeLines`
 * and stripping TUI status bars, input boxes, borders, and the echoed prompt.
 */
export function extractCleanReply(beforeLines = [], afterLines = [], sentMessage = '', program = '') {
	const prog = String(program || '').trim().toLowerCase()
	const beforeClean = (beforeLines || []).map((l) => cleanLineForReply(l, prog).trim()).filter(Boolean)
	const afterClean = (afterLines || []).map((l) => cleanLineForReply(l, prog))

	const promptTokens = String(sentMessage || '')
		.trim()
		.split(/\r?\n/)
		.map((s) => s.trim())
		.filter((s) => s.length >= 4)
	const promptAnchor = promptTokens[0] ? promptTokens[0].slice(0, 60).toLowerCase() : ''

	// Strategy 1: Anchor strictly after the LAST wrapped line of the echoed prompt on screen
	const normalizedSent = String(sentMessage || '').replace(/\s+/g, ' ').trim().toLowerCase()
	let startIdx = -1
	if (promptAnchor) {
		for (let i = afterClean.length - 1; i >= 0; i--) {
			const trimmed = afterClean[i].trim().toLowerCase()
			if (!trimmed) continue
			if (trimmed.includes(promptAnchor)) {
				// Advance past any wrapped continuation lines that are verbatim slices of sentMessage
				let endPrompt = i + 1
				while (endPrompt < afterClean.length) {
					const nextNorm = afterClean[endPrompt].replace(/\s+/g, ' ').trim().toLowerCase()
					if (!nextNorm) break
					if (nextNorm.length >= 6 && normalizedSent.includes(nextNorm)) {
						endPrompt++
					} else {
						break
					}
				}
				startIdx = endPrompt
				break
			}
		}
	}

	// Strategy 2: If prompt scrolled off or wasn't echoed verbatim, diff against beforeLines suffix
	let candidateLines
	if (startIdx >= 0) {
		candidateLines = afterClean.slice(startIdx)
	} else {
		const beforeCounts = new Map()
		for (const b of beforeClean) {
			beforeCounts.set(b, (beforeCounts.get(b) || 0) + 1)
		}
		candidateLines = []
		for (const raw of afterClean) {
			const t = raw.trim()
			if (!t) {
				if (candidateLines.length > 0) candidateLines.push('')
				continue
			}
			const cnt = beforeCounts.get(t) || 0
			if (cnt > 0) {
				beforeCounts.set(t, cnt - 1)
				continue
			}
			candidateLines.push(raw)
		}
	}

	// Strip TUI chrome and echoed continuation prompt lines
	const out = []
	for (const line of candidateLines) {
		const trimmed = line.trim()
		if (!trimmed) {
			if (out.length > 0 && out[out.length - 1] !== '') out.push('')
			continue
		}
		if (isChromeLine(trimmed, prog)) continue
		// Skip echoed multi-line prompt lines
		if (
			out.length === 0 &&
			promptTokens.some((tok) => tok.length >= 6 && trimmed.toLowerCase().includes(tok.slice(0, 48).toLowerCase()))
		) {
			continue
		}
		// Clean leading Codex bullet (`• answer` -> `answer`) on single-bullet output
		const cleaned = trimmed.replace(/^[•●]\s+/, '')
		if (!cleaned || isChromeLine(cleaned, prog)) continue
		out.push(cleaned)
	}

	while (out.length > 0 && out[0] === '') out.shift()
	while (out.length > 0 && out[out.length - 1] === '') out.pop()
	return out.join('\n').trim()
}
