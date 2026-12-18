import assert from 'node:assert/strict'
import test from 'node:test'
import {
	buildAgentRoster,
	extractCleanReply,
	fuzzyScore,
	fuzzyScorePane,
	normalizeHarnessAlias,
	resolveSmartAgentTarget
} from '../agent-comms.mjs'
import { detectHarnessFromScreen } from '../harness-detect.mjs'

function sampleDoc() {
	return {
		version: 1,
		workspaces: [
			{
				id: 'w1',
				name: 'machine',
				cwd: '/repo',
				tabs: [
					{
						id: 't1',
						name: 'chat',
						panes: [{ id: 'p1', seat_id: 'pane-1', program: 'sh', live_program: 'opencode', cwd: '/repo' }]
					},
					{
						id: 't2',
						name: 'Codex Review',
						panes: [{ id: 'p2', seat_id: 'pane-2', program: 'codex', live_program: 'codex', cwd: '/repo' }]
					},
					{
						id: 't3',
						name: 'Shell',
						panes: [{ id: 'p3', seat_id: 'pane-3', program: 'sh', live_program: 'sh', cwd: '/repo' }]
					}
				]
			},
			{
				id: 'w2',
				name: 'backend',
				cwd: '/srv',
				tabs: [
					{
						id: 't4',
						name: 'Grok',
						panes: [{ id: 'p4', seat_id: 'pane-4', program: 'grok', live_program: 'grok', cwd: '/srv' }]
					},
					{
						id: 't5',
						name: 'Second OpenCode',
						panes: [{ id: 'p5', seat_id: 'pane-5', program: 'opencode', live_program: 'opencode', cwd: '/srv' }]
					}
				]
			}
		]
	}
}

test('normalizeHarnessAlias maps natural harness names cleanly', () => {
	assert.equal(normalizeHarnessAlias('codex'), 'codex')
	assert.equal(normalizeHarnessAlias('@OpenCode'), 'opencode')
	assert.equal(normalizeHarnessAlias('claude-code'), 'claude')
	assert.equal(normalizeHarnessAlias('grok-build'), 'grok')
	assert.equal(normalizeHarnessAlias('antigravity'), 'agy')
	assert.equal(normalizeHarnessAlias('shell'), 'sh')
})

test('resolveSmartAgentTarget excludes caller automatically and resolves natural queries', () => {
	const doc = sampleDoc()

	// Caller is pane-1 (opencode in w1): asking `opencode` finds the OTHER opencode (pane-5), never self!
	const otherOc = resolveSmartAgentTarget(doc, 'opencode', { callerSeatId: 'pane-1' })
	assert.equal(otherOc.resolved?.seat_id, 'pane-5')

	// Asking `codex` or `@codex` resolves directly to pane-2
	assert.equal(resolveSmartAgentTarget(doc, '@codex', { callerSeatId: 'pane-1' }).resolved?.seat_id, 'pane-2')

	// Asking `other` from pane-1 prefers same-workspace coding agent (pane-2 in w1)!
	assert.equal(resolveSmartAgentTarget(doc, 'other', { callerSeatId: 'pane-1' }).resolved?.seat_id, 'pane-2')

	// Asking `self` or `current` resolves to caller
	assert.equal(resolveSmartAgentTarget(doc, 'self', { callerSeatId: 'pane-1' }).resolved?.seat_id, 'pane-1')

	// Asking `last` resolves to lastSenderSeatId
	assert.equal(
		resolveSmartAgentTarget(doc, 'last', { callerSeatId: 'pane-2', lastSenderSeatId: 'pane-1' }).resolved?.seat_id,
		'pane-1'
	)

	// Substring tab match (`review`) resolves cleanly to pane-2
	assert.equal(resolveSmartAgentTarget(doc, 'review', { callerSeatId: 'pane-1' }).resolved?.seat_id, 'pane-2')

	// Ambiguity when two non-self peers exist across different workspaces for an external caller
	const ambig = resolveSmartAgentTarget(doc, 'opencode', { callerSeatId: null })
	assert.equal(ambig.resolved, null)
	assert.equal(ambig.ambiguous, true)
	assert.equal(ambig.candidates?.length, 2)
	assert.match(ambig.error, /w1:t1:p1.*w2:t5:p5/)
})

test('buildAgentRoster puts peer coding agents ahead of self and plain shells', () => {
	const doc = sampleDoc()
	const roster = buildAgentRoster(doc, { callerSeatId: 'pane-1' })
	// First 3 should be peer coding agents (codex, grok, other opencode), then self (pane-1), then shell (pane-3)
	assert.equal(roster[roster.length - 1].seat_id, 'pane-3')
	assert.equal(roster[roster.length - 2].seat_id, 'pane-1')
	assert.equal(roster[roster.length - 2].is_self, true)
})

test('extractCleanReply strips OpenCode sidebar, Codex bullets/footers, and echoed prompts', () => {
	const ocBefore = [
		'  Old message                                     Context',
		'                                                  15,465 tokens',
		'  /                                               15.5K (0%) · 99.5% cache ctrl+p commands'
	]
	const ocAfter = [
		'  Old message                                     Context',
		'  ┃ Reply with just: PEER_OK_42                   15,465 tokens',
		'                                                  0% used',
		'  PEER_OK_42                                      ▼ MCP',
		'                                                  • osv Connected',
		'  Build · SubQ Savant 1.4 Free · 643ms · 56.5 tok/s',
		'  ╭────────────────────────────────────────╮',
		'  │                                        │',
		'  ╰────────────────────────────────────────╯',
		'  /                                               15.5K (0%) · 99.5% cache ctrl+p commands'
	]
	const ocReply = extractCleanReply(ocBefore, ocAfter, 'Reply with just: PEER_OK_42', 'opencode')
	assert.equal(ocReply, 'PEER_OK_42')

	const codexBefore = [
		'› Ask Codex to do anything',
		'  GPT-6.3-Astra high · ? for shortcuts'
	]
	const codexAfter = [
		'› Pick a 3-word secret passphrase.',
		'• silver-falcon-918',
		'  Worked for 4s · 3:25 AM',
		'› Ask Codex to do anything',
		'  GPT-6.3-Astra high · ? for shortcuts'
	]
	const codexReply = extractCleanReply(codexBefore, codexAfter, 'Pick a 3-word secret passphrase.', 'codex')
	assert.equal(codexReply, 'silver-falcon-918')
})

test('fuzzyScore and resolveSmartAgentTarget match custom pane names with partial, acronym, and typo queries', () => {
	const doc = sampleDoc()
	doc.workspaces[0].tabs[1].panes[0].name = 'Auth Reviewer'
	doc.workspaces[1].tabs[0].panes[0].name = 'Fleet 3 Deploy'

	assert.ok(fuzzyScore('auth rev', 'Auth Reviewer') > 500)
	assert.ok(fuzzyScore('reveiwer', 'Auth Reviewer') > 360)
	assert.ok(fuzzyScore('f3d', 'Fleet 3 Deploy') > 450)
	assert.equal(fuzzyScore('zzzzz', 'Auth Reviewer'), 0)

	// Exact custom name resolves directly
	assert.equal(resolveSmartAgentTarget(doc, 'Auth Reviewer').resolved?.seat_id, 'pane-2')
	// Multi-word partial match resolves cleanly
	assert.equal(resolveSmartAgentTarget(doc, 'auth rev').resolved?.seat_id, 'pane-2')
	// Partial pane label substring takes strict priority over unrelated workspace/cwd matches
	doc.workspaces[0].tabs[0].panes[0].cwd = '/tmp/fleet-deploy-notes'
	assert.equal(resolveSmartAgentTarget(doc, 'fleet').resolved?.seat_id, 'pane-4')
	// Typo-tolerant match resolves cleanly
	assert.equal(resolveSmartAgentTarget(doc, 'reveiwer').resolved?.seat_id, 'pane-2')
	// Acronym/subsequence match resolves cleanly
	assert.equal(resolveSmartAgentTarget(doc, 'f3d').resolved?.seat_id, 'pane-4')
	// Ranked fuzzy score puts exact custom label above unrelated panes
	const roster = buildAgentRoster(doc)
	const sAuth = fuzzyScorePane(roster.find((p) => p.seat_id === 'pane-2'), 'auth rev')
	const sOther = fuzzyScorePane(roster.find((p) => p.seat_id === 'pane-3'), 'auth rev')
	assert.ok(sAuth > sOther && sOther === 0)
})

test('detectHarnessFromScreen identifies live TUIs and reverts to null on plain shell prompt', () => {
	assert.equal(
		detectHarnessFromScreen(['Ask anything...', 'Build · SubQ Savant 1.4 Free OpenCode Go · max', 'shift+tab agents ctrl+p commands']),
		'opencode'
	)
	assert.equal(
		detectHarnessFromScreen(['› Ask Codex to do anything', '  GPT-6.3-Astra high · ? for shortcuts']),
		'codex'
	)
	// Plain shell prompt at the bottom returns null so exiting a harness cleanly reverts to `shell`!
	assert.equal(
		detectHarnessFromScreen(['shift+tab agents ctrl+p commands', 'user@host:~$ ']),
		null
	)
})
