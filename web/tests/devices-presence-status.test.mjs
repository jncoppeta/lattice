import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createDeviceRegistry, DEVICE_COLORS } from '../devices.mjs'
import { generateEphemeralName } from '../presence.mjs'
import { AgentStatusTracker, evaluateHarnessStatus, extractOscSignalsFromRawChunk } from '../agent-status.mjs'

test('device enrollment issues single-use 6-digit codes, assigns distinct colors, enforces unconfirmed first-pair gate, and revokes cleanly', () => {
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-dev-test-'))
	const filePath = path.join(dir, 'devices.json')
	try {
		let fakeNow = 1_700_000_000_000
		let fakeMono = 1000
		const reg = createDeviceRegistry({
			filePath,
			now: () => fakeNow,
			mono: () => fakeMono
		})

		assert.equal(reg.isGated(), false)

		// Mint 6-digit pairing code
		const started = reg.startPairing()
		assert.match(started.code, /^\d{6}$/)
		assert.equal(started.formatted_code.length, 7)

		// Wrong code fails without redeeming
		assert.throws(
			() => reg.redeemPairingCode({ code: started.code === '000000' ? '111111' : '000000' }),
			/Invalid/
		)

		// First browser pair succeeds in unconfirmed state (gate remains open until cookie echoes back)
		const first = reg.redeemPairingCode({
			code: started.code,
			label: 'iPhone 16',
			userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_0)'
		})
		assert.equal(first.unconfirmed, true)
		assert.equal(first.device.kind, 'phone')
		assert.equal(first.device.color, DEVICE_COLORS[1])
		assert.equal(reg.isGated(), false)

		// Single-use: re-using the same code fails
		assert.throws(() => reg.redeemPairingCode({ code: started.code }), /Invalid or expired/)

		// Sending cookie back confirms the device and closes the remote gate
		const auth = reg.authenticateRequest({
			socket: { remoteAddress: '203.0.113.5' },
			headers: {
				host: 'lui.omni-project.com',
				cookie: `lattice_device=${encodeURIComponent(first.token)}`
			}
		})
		assert.equal(auth.authenticated, true)
		assert.equal(auth.via, 'device')
		assert.equal(auth.device.id, first.device.id)
		assert.equal(reg.isGated(), true)

		// Unauthenticated remote request is now blocked with pairing_required
		const blocked = reg.authenticateRequest({
			socket: { remoteAddress: '203.0.113.9' },
			headers: { host: 'lui.omni-project.com' }
		})
		assert.equal(blocked.authenticated, false)
		assert.equal(blocked.pairing_required, true)

		// Second enrolled device gets a distinct color!
		const secondCode = reg.startPairing()
		const second = reg.redeemPairingCode({
			code: secondCode.code,
			label: 'MacBook Pro',
			userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)'
		})
		assert.equal(second.unconfirmed, false)
		assert.notEqual(second.device.color, first.device.color)

		// Revocation notifies listeners and keeps gate closed (one-way gate)
		let revokedFired = false
		reg.onRevoke(first.device.id, () => {
			revokedFired = true
		})
		assert.equal(reg.revokeDevice(first.device.id), true)
		assert.equal(revokedFired, true)
		assert.equal(reg.revokeDevice(second.device.id), true)
		assert.equal(reg.isGated(), true)
	} finally {
		fs.rmSync(dir, { recursive: true, force: true })
	}
})

test('generateEphemeralName returns Excalidraw-style 2-word names avoiding collisions', () => {
	const seen = new Set()
	for (let i = 0; i < 20; i++) {
		const name = generateEphemeralName(seen)
		assert.match(name, /^[A-Z][a-z]+ [A-Z][a-z]+$/)
		assert.equal(seen.has(name), false)
		seen.add(name)
	}
})

test('evaluateHarnessStatus accurately detects working, blocked, and idle across OpenCode, Codex, Claude, Grok, AGY, and shell', () => {
	// OpenCode working vs idle vs blocked
	assert.equal(
		evaluateHarnessStatus({
			program: 'opencode',
			screenLines: ['  Generating reply...', '  esc to interrupt']
		}).state,
		'working'
	)
	assert.equal(
		evaluateHarnessStatus({
			program: 'opencode',
			screenLines: ['  △ Permission required', '  Allow shell command?']
		}).state,
		'blocked'
	)
	assert.equal(
		evaluateHarnessStatus({
			program: 'opencode',
			screenLines: ['  Build · SubQ Savant', '  /    12.9K (0%)  ctrl+p commands']
		}).state,
		'idle'
	)

	// Codex working vs blocked vs idle (and Reconnect failed anti-FP + stale OSC title spinner override)
	assert.equal(
		evaluateHarnessStatus({
			program: 'codex',
			screenLines: ['• Working (4s • esc to interrupt)', '› Ask Codex to do anything']
		}).state,
		'working'
	)
	assert.equal(
		evaluateHarnessStatus({
			program: 'codex',
			oscTitle: '⠋ Codex',
			screenLines: [
				'• Hey Jackson! What are we working on today?',
				'Worked for 3s · 7:55 PM',
				'› Ask Codex to do anything',
				'GPT-6.3-Astra high · ~/Downloads'
			]
		}).state,
		'idle'
	)
	assert.equal(
		evaluateHarnessStatus({
			program: 'codex',
			screenLines: ['Reconnect failed (12s)', '› Ask Codex to do anything']
		}).state,
		'idle'
	)
	assert.equal(
		evaluateHarnessStatus({
			program: 'codex',
			screenLines: ['Allow command?', 'press enter to confirm or esc to cancel']
		}).state,
		'blocked'
	)

	// Claude OSC title spinner vs idle
	assert.equal(
		evaluateHarnessStatus({ program: 'claude', oscTitle: '⠋ Thinking' }).state,
		'working'
	)
	assert.equal(
		evaluateHarnessStatus({ program: 'claude', oscTitle: '✳ Ready' }).state,
		'idle'
	)

	// Grok Build [stop] chip vs splash braille anti-FP
	assert.equal(
		evaluateHarnessStatus({
			program: 'grok',
			screenLines: ['⠋ Thinking... [stop]', 'ctrl+.:shortcuts  esc:cancel']
		}).state,
		'working'
	)
	assert.equal(
		evaluateHarnessStatus({
			program: 'grok',
			screenLines: ['⣿ Grok Build Splash Logo', 'ctrl+.:shortcuts']
		}).state,
		'idle'
	)

	// Plain shell tpgid busy vs idle
	assert.equal(evaluateHarnessStatus({ program: 'sh', shellBusy: true }).state, 'working')
	assert.equal(evaluateHarnessStatus({ program: 'sh', shellBusy: false }).state, 'idle')

	// OSC extraction helper
	const sig = extractOscSignalsFromRawChunk('\x1b]2;⠋ Working\x07\x1b]9;4;1;-1\x07')
	assert.equal(sig.title, '⠋ Working')
	assert.equal(sig.progress, '4;1;-1')
})

test('AgentStatusTracker applies Herdr working->idle hysteresis and tracks done until markSeen', () => {
	let t = 1000
	const tracker = new AgentStatusTracker({ now: () => t })

	// Enters working immediately
	tracker.evaluate('pane-1', { program: 'opencode', screenLines: ['esc to interrupt'] })
	assert.equal(tracker.get('pane-1').state, 'working')

	// Single fallback-idle poll within 700ms does NOT prematurely drop working
	t += 200
	tracker.evaluate('pane-1', { program: 'opencode', screenLines: ['some redraw frame'] })
	assert.equal(tracker.get('pane-1').state, 'working')

	// Explicit visible_idle after >= 400ms transitions cleanly to `done`
	t += 400
	tracker.evaluate('pane-1', { program: 'opencode', screenLines: ['ctrl+p commands'] })
	assert.equal(tracker.get('pane-1').state, 'done')

	// Focusing/seeing the pane clears `done` -> `idle`
	assert.equal(tracker.markSeen('pane-1'), true)
	assert.equal(tracker.get('pane-1').state, 'idle')
})

test('OpenCode 2.6 interactive Questions and Permission prompts transition cleanly idle -> blocked -> working -> idle', () => {
	// Live OpenCode 2.6.7 Question tool screen (24-row PTY where footer may be clipped)
	const qRes = evaluateHarnessStatus({
		program: 'opencode',
		screenLines: [
			'   → Asked 1 question',
			'┃  Questions',
			'┃  Which environment should I deploy to?',
			'┃  1. Staging',
			'┃     Deploy to the staging environment first',
			'┃  2. Production',
			'┃  3. Type your own answer'
		]
	})
	assert.equal(qRes.state, 'blocked')
	assert.equal(qRes.kind, 'question')

	// OpenCode Permission prompt without triangle glyph
	const pRes = evaluateHarnessStatus({
		program: 'opencode',
		screenLines: ['Permission required', 'Bash: write /tmp/x', 'Allow once   Allow always   Reject']
	})
	assert.equal(pRes.state, 'blocked')
	assert.equal(pRes.kind, 'permission')

	// Once answered and back at rest (`ctrl+p commands`), scrolled-up `→ Asked 1 question` must NOT stick as blocked
	const idleRes = evaluateHarnessStatus({
		program: 'opencode',
		screenLines: [
			'   → Asked 1 question',
			'   Answered: Staging',
			'Build · SubQ Savant 1.4 Free · 4.2s',
			'shift+tab agents  ctrl+p commands'
		]
	})
	assert.equal(idleRes.state, 'idle')
})
