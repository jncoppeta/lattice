import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { spawn } from 'node:child_process'
import { createControlBus } from '../control-bus.mjs'
import {
	createSecretPromptStore,
	MAX_PENDING_PROMPTS,
	MAX_SECRET_BYTES
} from '../secret-prompt-store.mjs'

test('secret prompt submit delivers secret once and never leaks secret in snapshots', async () => {
	const broadcasts = []
	const store = createSecretPromptStore({
		getViewerCount: () => 2,
		onChange: (snap) => broadcasts.push(snap),
		readComm: (pid) => (pid === 4242 ? 'pogo' : null),
		resolvePaneContext: ({ seatId }) =>
			seatId === 'seat-1'
				? {
						seat_id: 'seat-1',
						pane_id: 'p1',
						workspace_id: 'w1',
						workspace_name: 'pogo-work',
						tab_id: 't1',
						tab_title: 'main',
						pane_title: 'agent',
						harness: 'agy'
					}
				: null
	})

	const handle = store.request({
		program: 'pogo',
		caller_pid: 4242,
		title: 'Pogo Passphrase Request',
		prompt: "Enter passphrase for key '.env.enc'",
		hint: 'Unlock existing file.',
		file: '.env.enc',
		kind: 'open',
		seat_id: 'seat-1',
		timeout_ms: 10_000
	})

	assert.ok(handle.id && handle.id.startsWith('sec_'))
	assert.equal(broadcasts.length, 1)
	assert.equal(broadcasts[0].length, 1)
	const meta = broadcasts[0][0]
	assert.equal(meta.id, handle.id)
	assert.equal(meta.program, 'pogo')
	assert.equal(meta.caller_comm, 'pogo')
	assert.equal(meta.workspace_name, 'pogo-work')
	assert.equal(meta.harness, 'agy')
	assert.equal('secret' in meta, false)

	const secretVal = 'correct horse battery staple 99'
	const ack = store.respond(handle.id, { action: 'submit', secret: secretVal })
	assert.equal(ack.ok, true)
	assert.equal(ack.status, 'submitted')
	assert.equal('secret' in ack, false)

	const res = await handle.promise
	assert.equal(res.ok, true)
	assert.equal(res.status, 'submitted')
	assert.equal(res.secret, secretVal)

	// Modal dismissed across all clients, and secret never appeared in any broadcast
	assert.equal(broadcasts.length, 2)
	assert.deepEqual(broadcasts[1], [])
	assert.equal(JSON.stringify(broadcasts).includes(secretVal), false)

	// One-shot enforcement: replay returns 404
	const replay = store.respond(handle.id, { action: 'submit', secret: 'other' })
	assert.equal(replay.ok, false)
	assert.equal(replay.httpStatus, 404)
})

test('secret prompt cancel, abort, timeout, and no-viewer flows', async () => {
	let viewers = 0
	const broadcasts = []
	const store = createSecretPromptStore({
		getViewerCount: () => viewers,
		onChange: (snap) => broadcasts.push(snap)
	})

	// 0 viewers + require_viewer=true -> immediate no_viewer without enqueuing
	const noViewer = await store.request({ prompt: 'pw', require_viewer: true }).promise
	assert.equal(noViewer.ok, false)
	assert.equal(noViewer.status, 'no_viewer')
	assert.equal(store.snapshot().length, 0)

	viewers = 1

	// Cancel by user
	const hCancel = store.request({ prompt: 'pw', timeout_ms: 10_000 })
	assert.equal(store.snapshot().length, 1)
	const cancelAck = store.respond(hCancel.id, { action: 'cancel' })
	assert.equal(cancelAck.ok, true)
	assert.equal(cancelAck.status, 'cancelled')
	const cancelRes = await hCancel.promise
	assert.equal(cancelRes.ok, false)
	assert.equal(cancelRes.status, 'cancelled')
	assert.equal(store.snapshot().length, 0)

	// Abort by requester disconnect (Ctrl-C / socket close)
	const ac = new AbortController()
	const hAbort = store.request({ prompt: 'pw', timeout_ms: 10_000 }, { abortSignal: ac.signal })
	assert.equal(store.snapshot().length, 1)
	ac.abort()
	const abortRes = await hAbort.promise
	assert.equal(abortRes.ok, false)
	assert.equal(abortRes.status, 'cancelled')
	assert.equal(store.snapshot().length, 0)

	// Timeout (minimum clamp is 1000ms)
	const hTimeout = store.request({ prompt: 'pw', timeout_ms: 1000 })
	const timeoutRes = await hTimeout.promise
	assert.equal(timeoutRes.ok, false)
	assert.equal(timeoutRes.status, 'timeout')
	assert.equal(store.snapshot().length, 0)
})

test('secret prompt enforces NUL check, max size, and max pending cap', async () => {
	const store = createSecretPromptStore({ getViewerCount: () => 1 })
	const h = store.request({ prompt: 'pw', timeout_ms: 10_000 })

	const nul = store.respond(h.id, { action: 'submit', secret: 'abc\x00def' })
	assert.equal(nul.ok, false)
	assert.equal(nul.httpStatus, 400)

	const huge = store.respond(h.id, { action: 'submit', secret: 'a'.repeat(MAX_SECRET_BYTES + 1) })
	assert.equal(huge.ok, false)
	assert.equal(huge.httpStatus, 400)

	// Entry stays pending after invalid attempts until valid cancel
	assert.equal(store.snapshot().length, 1)
	store.respond(h.id, { action: 'cancel' })
	await h.promise

	// Cap pending prompts at MAX_PENDING_PROMPTS
	const handles = []
	for (let i = 0; i < MAX_PENDING_PROMPTS; i++) {
		handles.push(store.request({ prompt: `p${i}`, timeout_ms: 10_000 }))
	}
	assert.equal(store.snapshot().length, MAX_PENDING_PROMPTS)

	const overflow = await store.request({ prompt: 'overflow', timeout_ms: 10_000 }).promise
	assert.equal(overflow.ok, false)
	assert.equal(overflow.status, 'too_many_pending')

	store.shutdown()
	await Promise.all(handles.map((x) => x.promise))
	assert.equal(store.snapshot().length, 0)
})

test('control-bus rejects secret.prompt via dispatch (HTTP RPC) and delivers via Unix bus.sock to lattice CLI', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-secret-bus-'))
	const sockPath = path.join(tmpDir, 'bus.sock')
	const prevBusSock = process.env.LATTICE_BUS_SOCKET
	const prevDataDir = process.env.LATTICE_DATA_DIR
	process.env.LATTICE_BUS_SOCKET = sockPath
	process.env.LATTICE_DATA_DIR = tmpDir

	let latestBroadcast = []
	const fakePresence = {
		snapshotViewers: () => [{ sessionId: 'v1', active: true }],
		broadcastSecretPrompts: (prompts) => {
			latestBroadcast = prompts
		}
	}
	const bus = createControlBus({
		runtimeDir: tmpDir,
		presence: fakePresence
	})
	bus.startBusSocket()

	try {
		// HTTP /api/rpc path (controlBus.dispatch) MUST reject secret.prompt
		await assert.rejects(
			() => bus.dispatch('secret.prompt', { prompt: 'stolen?' }),
			/only permitted over the local Unix bus socket/
		)
		// Metadata-only secret.status is allowed
		const st = await bus.dispatch('secret.status', {})
		assert.equal(st.ok, true)
		assert.equal(st.viewers, 1)

		const binPath = path.resolve(import.meta.dirname, '../../target/release/lattice')
		if (!fs.existsSync(binPath)) return

		// 1. CLI --status probe exits 0 with viewers=1
		const statusRun = await new Promise((resolve) => {
			const child = spawn(binPath, ['secret-prompt', '--status'], {
				env: { ...process.env, LATTICE_BUS_SOCKET: sockPath, LATTICE_RUNTIME_DIR: tmpDir }
			})
			let out = ''
			child.stdout.on('data', (c) => (out += c.toString('utf8')))
			child.on('close', (code) => resolve({ code, out }))
		})
		assert.equal(statusRun.code, 0)
		assert.equal(JSON.parse(statusRun.out.trim()).viewers, 1)

		// 2. CLI secret-prompt waits on bus.sock -> UI responds -> CLI outputs ONLY the secret on stdout
		const cliPromise = new Promise((resolve) => {
			const child = spawn(
				binPath,
				[
					'secret-prompt',
					'--title',
					'Pogo Passphrase Request',
					'--program',
					'pogo',
					'--file',
					'.env.prod',
					'--kind',
					'open',
					'--prompt',
					"Enter passphrase for key '.env.prod'",
					'--require-viewer'
				],
				{
					env: { ...process.env, LATTICE_BUS_SOCKET: sockPath, LATTICE_RUNTIME_DIR: tmpDir }
				}
			)
			let stdout = ''
			let stderr = ''
			child.stdout.on('data', (c) => (stdout += c.toString('utf8')))
			child.stderr.on('data', (c) => (stderr += c.toString('utf8')))
			child.on('close', (code) => resolve({ code, stdout, stderr }))
		})

		// Wait until prompt arrives in the store
		const deadline = Date.now() + 3000
		while (bus.getSecretPrompts().length === 0 && Date.now() < deadline) {
			await new Promise((r) => setTimeout(r, 15))
		}
		const pending = bus.getSecretPrompts()
		assert.equal(pending.length, 1)
		assert.equal(pending[0].program, 'pogo')
		assert.equal(pending[0].file, '.env.prod')
		assert.equal(latestBroadcast.length, 1)

		const delivered = 'pkexec-grade-secret-phrase-12345'
		const ack = bus.respondSecretPrompt(pending[0].id, { action: 'submit', secret: delivered })
		assert.equal(ack.ok, true)

		const cliRes = await cliPromise
		assert.equal(cliRes.code, 0, `stderr=${cliRes.stderr}`)
		assert.equal(cliRes.stdout, `${delivered}\n`)
		assert.equal(cliRes.stderr, '')
		assert.equal(bus.getSecretPrompts().length, 0)
		assert.equal(latestBroadcast.length, 0)
	} finally {
		bus.shutdown()
		if (prevBusSock === undefined) delete process.env.LATTICE_BUS_SOCKET
		else process.env.LATTICE_BUS_SOCKET = prevBusSock
		if (prevDataDir === undefined) delete process.env.LATTICE_DATA_DIR
		else process.env.LATTICE_DATA_DIR = prevDataDir
		fs.rmSync(tmpDir, { recursive: true, force: true })
	}
})
