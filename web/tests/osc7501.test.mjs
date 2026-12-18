import test from 'node:test'
import assert from 'node:assert/strict'
import {
	extractOsc7501FromChunk,
	normalizeReportedApp,
	parseOsc7501Payload
} from '../src/lib/terminal/osc7501.ts'

test('parseOsc7501Payload parses working, blocked, done, and base64 msg cleanly', () => {
	const msgB64 = Buffer.from('Approve git push?', 'utf8').toString('base64')
	const parsed = parseOsc7501Payload(`state=blocked:kind=permission:app=claude-code:msg=${msgB64}`)
	assert.deepEqual(parsed, {
		state: 'blocked',
		kind: 'permission',
		app: 'claude-code',
		message: 'Approve git push?'
	})
	assert.equal(normalizeReportedApp(parsed?.app), 'claude')

	const work = parseOsc7501Payload('state=working:progress=65:app=grok-build')
	assert.deepEqual(work, { state: 'working', progress: 65, app: 'grok-build' })
	assert.equal(normalizeReportedApp(work?.app), 'grok')
})

test('extractOsc7501FromChunk finds BEL and ST terminated sequences in raw PTY output', () => {
	const raw = 'hello\x1b]7501;state=working:app=codex\x07world\x1b]7501;state=idle:app=codex\x1b\\!'
	const list = extractOsc7501FromChunk(raw)
	assert.equal(list.length, 2)
	assert.equal(list[0].state, 'working')
	assert.equal(list[1].state, 'idle')
})
