#!/usr/bin/env node
/**
 * Live 3-agent timed DAG behavior verification script.
 *
 * Spawns 3 fresh OpenCode agent panes inside a dedicated Lattice workspace
 * (each in its own isolated temp directory), sends them the exact same natural
 * user prompts WITHOUT mentioning "lattice" or CLI commands, followed by timed
 * 2nd and 3rd prompts, and verifies whether every agent autonomously discovers
 * and manages its own real per-pane Lattice DAG (`lattice.dag/v1`).
 */

import { execFileSync, spawn } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const CLI = path.join(os.homedir(), '.local', 'bin', 'lattice')
const API = process.env.LATTICE_UI_URL || 'http://127.0.0.1:7330'
const AGENT_COUNT = Math.max(1, Number(process.argv.find((a) => a.startsWith('--count='))?.split('=')[1] || 3))
const KEEP = process.argv.includes('--keep')
const RUN_ID = `daglive-${Date.now().toString(36)}`
const WORK_ROOT = path.join(os.tmpdir(), RUN_ID)
const WS_NAME = `dag-live-${Date.now().toString(36).slice(-4)}`

function rpc(method, params = {}) {
	return fetch(`${API}/api/rpc`, {
		method: 'POST',
		headers: { 'content-type': 'application/json' },
		body: JSON.stringify({ method, params })
	})
		.then((r) => r.json())
		.then((d) => {
			if (d.error) throw new Error(`${method}: ${d.error.message || JSON.stringify(d.error)}`)
			return d.result
		})
}

function cliJson(args) {
	const out = execFileSync(CLI, ['--json', ...args], { encoding: 'utf8' })
	return JSON.parse(out)
}

function runCliAsync(args, timeoutMs = 150000) {
	return new Promise((resolve) => {
		const started = Date.now()
		const child = spawn(CLI, ['--json', ...args], { stdio: ['ignore', 'pipe', 'pipe'] })
		let stdout = ''
		let stderr = ''
		const timer = setTimeout(() => {
			child.kill('SIGTERM')
		}, timeoutMs)
		child.stdout.on('data', (d) => (stdout += d.toString('utf8')))
		child.stderr.on('data', (d) => (stderr += d.toString('utf8')))
		child.on('close', (code) => {
			clearTimeout(timer)
			let parsed = null
			try {
				parsed = JSON.parse(stdout.trim())
			} catch {
				/* non-json */
			}
			resolve({
				ok: code === 0,
				code,
				ms: Date.now() - started,
				parsed,
				stdout: stdout.trim().slice(0, 400),
				stderr: stderr.trim().slice(0, 400)
			})
		})
	})
}

async function getDag(seatId) {
	const res = await rpc('dag.status', { target: seatId, format: 'full' })
	return res.dag
}

async function sleep(ms) {
	return new Promise((r) => setTimeout(r, ms))
}

async function waitForIdle(seatId, maxMs = 95000, minWaitMs = 6000) {
	const t0 = Date.now()
	await sleep(minWaitMs)
	let idleStreak = 0
	while (Date.now() - t0 < maxMs) {
		const st = await rpc('session.pane.status', { target: seatId }).catch(() => null)
		const state = st?.state || 'idle'
		if (state === 'idle' || state === 'done') {
			idleStreak += 1
			if (idleStreak >= 2) return { ok: true, ms: Date.now() - t0, state }
		} else {
			idleStreak = 0
		}
		await sleep(1500)
	}
	return { ok: false, ms: Date.now() - t0, state: 'timeout' }
}

async function sendPromptToAgent(agent, prompt, timeoutMs = 110000) {
	const t0 = Date.now()
	await rpc('agent.tell', {
		target: agent.seat_id,
		message: prompt,
		no_header: true,
		submit: true
	})
	const settled = await waitForIdle(agent.seat_id, timeoutMs, 8000)
	const dag = await getDag(agent.seat_id)
	const screenRes = await rpc('agent.read', { target: agent.seat_id, lines: 35 }).catch(() => ({ text: '' }))
	return {
		label: agent.label,
		seat_id: agent.seat_id,
		target: agent.target,
		ms: Date.now() - t0,
		settled: settled.ok,
		pane_state: settled.state,
		dag_state: dag.state,
		dag_title: dag.title,
		nodes: dag.nodes.length,
		done: dag.done_count,
		total: dag.total,
		pct: dag.pct,
		node_summary: dag.nodes.map((n) => `${n.id}:${n.state}`).join(','),
		rework_nodes: dag.nodes.filter((n) => n.rework_of).map((n) => n.id),
		screen_tail: String(screenRes?.text || '').split('\n').slice(-10).join('\n')
	}
}

async function main() {
	fs.mkdirSync(WORK_ROOT, { recursive: true })
	const agents = []
	let wsId = null

	try {
		console.log(`\n=== SPAWNING ${AGENT_COUNT} FRESH OPENCODE AGENTS (workspace: ${WS_NAME}) ===`)
		for (let i = 1; i <= AGENT_COUNT; i++) {
			const label = `DagAgent-${i}`
			const cwd = path.join(WORK_ROOT, `agent-${i}`)
			fs.mkdirSync(cwd, { recursive: true })
			const t0 = Date.now()
			const spawned = await rpc('agent.open', {
				harness: 'opencode',
				workspace: wsId || WS_NAME,
				name: label,
				cwd,
				focus: i === 1,
				wait_ready: true,
				timeout_ms: 30000
			})
			wsId = spawned.workspace_id
			agents.push({
				index: i,
				label,
				cwd,
				seat_id: spawned.seat_id,
				target: spawned.target,
				dag_file: spawned.dag_file,
				spinup_ms: Date.now() - t0
			})
			console.log(`  [${i}/${AGENT_COUNT}] ${label} -> ${spawned.target} (${spawned.seat_id}) ready=${spawned.ready} in ${Date.now() - t0}ms | cwd=${cwd}`)
		}

		// Brief settle so OpenCode TUI input prompt is completely ready
		await sleep(2500)

		// ── PROMPT 1 (t=0): Natural user prompt — ZERO mention of "lattice" ──
		const prompt1 =
			'Make a DAG for yourself for building a small web app consisting of: understand user request, refine UI, refine requirements, make app, test app, code review, and final verify. Set up this DAG now and reply "DAG_READY" once it is created — do not build the app yet.'
		console.log(`\n=== PROMPT 1 (all ${AGENT_COUNT} agents in parallel — NO mention of "lattice") ===`)
		const r1 = await Promise.all(agents.map((a) => sendPromptToAgent(a, prompt1, 95000)))
		for (const x of r1) {
			console.log(
				`  [P1] ${x.label} (${x.target}): ${x.nodes} nodes [${x.done}/${x.total} ${x.pct}% ${x.dag_state}] title="${x.dag_title}" (${x.ms}ms, settled=${x.settled}) -> ${x.node_summary}`
			)
		}

		// Timed gap before Prompt 2
		console.log('\n... waiting 5s before timed Prompt 2 ...')
		await sleep(5000)

		// ── PROMPT 2: Build the app & advance early/middle DAG nodes ──────────
		const prompt2 =
			'Now build a clean single-file HTML/JS counter app in index.html in your current directory (with increment, decrement, reset buttons, keyboard +/- support, and dark styling). Work through understand, refine UI, refine requirements, and make app, updating your DAG as you complete each step, then pause before testing and reply "APP_BUILT".'
		console.log(`\n=== PROMPT 2 (timed parallel execution across all ${AGENT_COUNT} agents) ===`)
		const r2 = await Promise.all(agents.map((a) => sendPromptToAgent(a, prompt2, 120000)))
		for (const x of r2) {
			const agent = agents.find((a) => a.seat_id === x.seat_id)
			const hasHtml = fs.existsSync(path.join(agent.cwd, 'index.html'))
			console.log(
				`  [P2] ${x.label} (${x.target}): [${x.done}/${x.total} ${x.pct}% ${x.dag_state}] index.html=${hasHtml} (${x.ms}ms, settled=${x.settled}) -> ${x.node_summary}`
			)
		}

		// Timed gap before Prompt 3
		console.log('\n... waiting 5s before timed Prompt 3 ...')
		await sleep(5000)

		// ── PROMPT 3: Test, review, and drive DAG to 100% completion ──────────
		const prompt3 =
			'Now finish the remaining test, code review, and final verify steps on index.html (verify buttons, ARIA labels, and script syntax with node or quick checks). Update your DAG nodes with concise results until your entire DAG is 100% done, then reply "ALL_DONE".'
		console.log(`\n=== PROMPT 3 (timed parallel verification & completion across all ${AGENT_COUNT} agents) ===`)
		const r3 = await Promise.all(agents.map((a) => sendPromptToAgent(a, prompt3, 120000)))
		let passedCount = 0
		for (const x of r3) {
			const agent = agents.find((a) => a.seat_id === x.seat_id)
			const hasHtml = fs.existsSync(path.join(agent.cwd, 'index.html'))
			const dagOnDisk = fs.existsSync(agent.dag_file)
			const ok = x.nodes >= 5 && x.done === x.total && x.total >= 5 && x.dag_state === 'done' && hasHtml
			if (ok) passedCount += 1
			console.log(
				`  [P3] ${x.label} (${x.target}): PASS=${ok} [${x.done}/${x.total} ${x.pct}% ${x.dag_state}] html=${hasHtml} dagFile=${dagOnDisk} (${x.ms}ms) -> ${x.node_summary}`
			)
			if (!ok) {
				console.log(`       screen tail:\n${x.screen_tail.split('\n').map((l) => '         ' + l).join('\n')}`)
			}
		}

		console.log(`\n=== FINAL SUMMARY: ${passedCount}/${AGENT_COUNT} AGENTS AUTONOMOUSLY BUILT & MANAGED THEIR LIVE DAG TO 100% DONE ===`)
		if (passedCount < AGENT_COUNT) {
			process.exitCode = 1
		}
	} finally {
		if (!KEEP && wsId) {
			console.log(`\nCleaning up workspace ${wsId} and ${WORK_ROOT}...`)
			await rpc('session.workspace.close', { workspace_id: wsId, force: true }).catch(() => {})
			fs.rmSync(WORK_ROOT, { recursive: true, force: true })
			// Verify auto-deletion of all test DAG files
			const remaining = agents.filter((a) => fs.existsSync(a.dag_file)).length
			console.log(`Cleanup complete | leftover .dag.json files: ${remaining} (must be 0)`)
		} else if (wsId) {
			console.log(`\n--keep set: workspace ${wsId} and ${WORK_ROOT} preserved for inspection.`)
		}
	}
}

main().catch((err) => {
	console.error(err)
	process.exit(1)
})
