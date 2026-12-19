#!/usr/bin/env node
/**
 * Lattice Per-Agent DAG Swarmed Scale & Timed-Prompt Test Harness
 *
 * Usage:
 *   node web/scripts/dag-swarm-test.mjs --scale 36
 *   node web/scripts/dag-swarm-test.mjs --live
 *   node web/scripts/dag-swarm-test.mjs --scale 36 --live
 */

import { execFile, execFileSync } from 'node:child_process'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { performance } from 'node:perf_hooks'
import { promisify } from 'node:util'

const execFileAsync = promisify(execFile)
const LATTICE = path.join(os.homedir(), '.local/bin/lattice')
const BUS_SOCK =
	process.env.LATTICE_BUS_SOCKET ||
	path.join(process.env.XDG_STATE_HOME || path.join(os.homedir(), '.local/state'), 'lattice/run/bus.sock')

const args = process.argv.slice(2)
const runLive = args.includes('--live')
const scaleIdx = args.indexOf('--scale')
const scaleCount = scaleIdx !== -1 ? Math.max(4, Number(args[scaleIdx + 1]) || 36) : args.includes('--live') ? 0 : 36
const outIdx = args.indexOf('--out')
const outDir = outIdx !== -1 ? args[outIdx + 1] : ''

function cli(...a) {
	return execFileSync(LATTICE, a, { encoding: 'utf8', timeout: 240000 }).trim()
}
function cliJson(...a) {
	return JSON.parse(cli(...a, '--json'))
}
async function cliAsync(...a) {
	const { stdout } = await execFileAsync(LATTICE, a, { encoding: 'utf8', timeout: 240000 })
	return stdout.trim()
}
async function cliJsonAsync(...a) {
	return JSON.parse(await cliAsync(...a, '--json'))
}

/** Persistent pipelined NDJSON Unix-socket bus client for raw engine benchmarks */
function createBusClient() {
	return new Promise((resolve, reject) => {
		const sock = net.connect(BUS_SOCK)
		sock.setNoDelay(true)
		let seq = 0
		let buf = ''
		const pending = new Map()
		sock.on('data', (chunk) => {
			buf += chunk.toString('utf8')
			let nl
			while ((nl = buf.indexOf('\n')) !== -1) {
				const line = buf.slice(0, nl).trim()
				buf = buf.slice(nl + 1)
				if (!line) continue
				const msg = JSON.parse(line)
				const entry = pending.get(msg.id)
				if (entry) {
					pending.delete(msg.id)
					if (msg.error) entry.reject(new Error(msg.error.message || JSON.stringify(msg.error)))
					else entry.resolve(msg.result)
				}
			}
		})
		sock.on('error', reject)
		sock.on('connect', () => {
			resolve({
				call(method, params = {}) {
					const id = ++seq
					return new Promise((res, rej) => {
						pending.set(id, { resolve: res, reject: rej })
						sock.write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params })}\n`)
					})
				},
				close() {
					sock.end()
				}
			})
		})
	})
}

function stats(arr) {
	const s = [...arr].sort((a, b) => a - b)
	const pct = (p) => s[Math.min(s.length - 1, Math.floor((p / 100) * s.length))] || 0
	const avg = s.reduce((a, b) => a + b, 0) / Math.max(1, s.length)
	return {
		count: s.length,
		min_ms: +s[0].toFixed(3),
		p50_ms: +pct(50).toFixed(3),
		p95_ms: +pct(95).toFixed(3),
		max_ms: +s[s.length - 1].toFixed(3),
		avg_ms: +avg.toFixed(3)
	}
}

async function runSwarmedScale(count) {
	console.log(`\n=== SWARMED SCALE TEST (${count} CONCURRENT AGENT PANES + DAGS) ===`)
	const bus = await createBusClient()
	const wsName = `DagSwarm${count}`
	const templates = ['code-review', 'feature-build', 'bug-triage', 'security-audit', 'release-verify']
	const spawned = []
	const dagFiles = []

	try {
		try {
			await bus.call('session.workspace.close', { workspace_id: wsName, force: true })
		} catch {
			/* ignore */
		}

		// 1. Create workspace + N panes (measuring auto-blank-DAG creation)
		const tSpawn0 = performance.now()
		const ws = await bus.call('session.workspace.open', { name: wsName, program: 'sh', label: 'Swarm-1', cwd: '/tmp' })
		spawned.push({ target: ws.target, seat_id: ws.seat_id, label: 'Swarm-1', file: ws.dag_file })
		dagFiles.push(ws.dag_file)

		// Spawn remaining N-1 panes across tabs in parallel bursts of 8
		for (let i = 2; i <= count; i += 8) {
			const batch = []
			for (let j = i; j < Math.min(i + 8, count + 1); j++) {
				const label = `Swarm-${j}`
				batch.push(
					bus
						.call('session.tab.open', { workspace_id: ws.workspace_id, name: label, program: 'sh', cwd: '/tmp' })
						.then((r) => ({ target: r.target, seat_id: r.seat_id, label, file: r.dag_file }))
				)
			}
			const created = await Promise.all(batch)
			for (const c of created) {
				spawned.push(c)
				dagFiles.push(c.file)
			}
		}
		const spawnTotalMs = +(performance.now() - tSpawn0).toFixed(1)
		await new Promise((r) => setTimeout(r, 80))
		const onDiskCount = dagFiles.filter((f) => f && fs.existsSync(f)).length
		console.log(`1) Spawned ${spawned.length} panes in ${spawnTotalMs}ms (${(spawnTotalMs / spawned.length).toFixed(1)}ms/pane) | blank .dag.json on disk: ${onDiskCount}/${spawned.length}`)

		// 2. Load premade templates on first half, build custom DAGs on third quarter, clone onto fourth quarter!
		const tplLat = []
		const customLat = []
		const cloneLat = []
		const half = Math.floor(count / 2)
		const threeQuarter = Math.floor((count * 3) / 4)

		await Promise.all(
			spawned.slice(0, half).map(async (p, idx) => {
				const tpl = templates[idx % templates.length]
				const t0 = performance.now()
				await bus.call('dag.load', { target: p.seat_id, template: tpl })
				tplLat.push(performance.now() - t0)
			})
		)
		await Promise.all(
			spawned.slice(half, threeQuarter).map(async (p, idx) => {
				const t0 = performance.now()
				await bus.call('dag.create', {
					target: p.seat_id,
					title: `Custom Flow ${idx + 1}`,
					nodes: 'init:Setup,build:Compile>init,lint:Lint>init,test:Verify>build+lint,ship:Deploy>test'
				})
				customLat.push(performance.now() - t0)
			})
		)
		await Promise.all(
			spawned.slice(threeQuarter).map(async (p, idx) => {
				const src = spawned[half + (idx % Math.max(1, threeQuarter - half))]
				const t0 = performance.now()
				await bus.call('dag.clone', { source: src.seat_id, target: p.seat_id, reset: true })
				cloneLat.push(performance.now() - t0)
			})
		)

		console.log('2) Template load (bus.sock):', stats(tplLat))
		console.log('   Custom DAG build (bus.sock):', stats(customLat))
		console.log('   Agent-to-agent clone (bus.sock):', stats(cloneLat))

		// 3. Concurrent batch transitions + rework loops across ALL N agents!
		const batchLat = []
		const reworkLat = []
		await Promise.all(
			spawned.map(async (p, idx) => {
				const st = await bus.call('dag.status', { target: p.seat_id })
				const firstNode = st.dag.nodes[0].id
				const secondNode = st.dag.nodes[1].id
				const lastNode = st.dag.nodes[st.dag.nodes.length - 1].id

				const t0 = performance.now()
				await bus.call('dag.batch', {
					target: p.seat_id,
					ops: `pass:${firstNode}=Step 1 verified,fail:${secondNode}=Injected defect #${idx + 1}`
				})
				batchLat.push(performance.now() - t0)

				const t1 = performance.now()
				await bus.call('dag.rework', {
					target: p.seat_id,
					node: secondNode,
					reason: `Fix defect #${idx + 1}`,
					rerun: [lastNode]
				})
				reworkLat.push(performance.now() - t1)

				await bus.call('dag.batch', {
					target: p.seat_id,
					ops: `pass:${secondNode}#2=Fixed & verified,pass:${lastNode}#2=Green`
				})
			})
		)
		console.log('3) Batch transitions (bus.sock):', stats(batchLat))
		console.log('   Rework + rerun clone (bus.sock):', stats(reworkLat))

		// 4. Cold Rust CLI latency benchmark across 10 commands (status, batch, clone, rework, list)
		const cliLat = []
		for (let i = 0; i < 10; i++) {
			const t0 = performance.now()
			cli('dag', 'status', '-t', spawned[i].target)
			cliLat.push(performance.now() - t0)
		}
		console.log('4) Cold Rust CLI `lattice dag status` (10 runs):', stats(cliLat))

		// 5. Fleet list & auto-cleanup deletion on workspace close
		const listRes = await bus.call('dag.list', {})
		console.log(`5) Fleet dag.list count: ${listRes.dags.length} live DAGs`)

		const tClose0 = performance.now()
		await bus.call('session.workspace.close', { workspace_id: ws.workspace_id, force: true })
		const closeMs = +(performance.now() - tClose0).toFixed(1)
		const remainingFiles = dagFiles.filter((f) => f && fs.existsSync(f)).length
		console.log(`6) Closed ${count} panes in ${closeMs}ms | remaining .dag.json files on disk: ${remainingFiles} (MUST BE 0)`)
		if (remainingFiles !== 0) {
			throw new Error(`Expected 0 leftover .dag.json files, found ${remainingFiles}`)
		}
	} finally {
		try {
			await bus.call('session.workspace.close', { workspace_id: wsName, force: true })
		} catch {
			/* ignore */
		}
		bus.close()
	}
}

async function runLiveTimedOpenCodeSwarm() {
	console.log('\n=== LIVE TIMED-PROMPT OPENCODE MULTI-AGENT DAG SWARM ===')
	const workDir = '/tmp/lattice-dag-swarm'
	fs.rmSync(workDir, { recursive: true, force: true })
	fs.mkdirSync(workDir, { recursive: true })

	// Seed auth.mjs with deliberate security defect for code-review + rework verification
	fs.writeFileSync(
		path.join(workDir, 'auth.mjs'),
		`// Deliberately flawed auth helper for timed code-review + rework test\nexport function verifyToken(provided, expected) {\n  // BUG: non-constant-time comparison and accepts empty token when expected is empty\n  return provided == expected;\n}\n`,
		'utf8'
	)

	const wsName = 'DagLiveSwarm'
	try {
		try {
			cli('workspace', 'close', wsName, '--force')
		} catch {
			/* ignore */
		}

		// Spin up 3 live OpenCode agents in parallel!
		const tBoot0 = performance.now()
		const first = cliJson(
			'workspace', 'open', wsName,
			'--program', 'opencode',
			'--label', 'Rev-Template',
			'--cwd', workDir,
			'--wait-ready'
		)
		const [builder, cloner] = await Promise.all([
			cliJsonAsync('spawn', 'opencode', '--workspace', first.workspace_id, '--name', 'Custom-Builder', '--cwd', workDir, '--wait-ready'),
			cliJsonAsync('spawn', 'opencode', '--workspace', first.workspace_id, '--name', 'Clone-Verifier', '--cwd', workDir, '--wait-ready')
		])
		console.log(
			`Spun up 3 live OpenCode agents in ${((performance.now() - tBoot0) / 1000).toFixed(2)}s:`,
			{ rev: first.target, builder: builder.target, cloner: cloner.target }
		)

		// Timed Prompt 1 & 2 IN PARALLEL:
		//   - Rev-Template uses premade `code-review`, fails `security`, reworks `security#2`, fixes auth.mjs, passes `verdict#2`!
		//   - Custom-Builder creates its OWN custom DAG from scratch, builds lru.mjs + lru.test.mjs, passes all nodes!
		const tRun0 = performance.now()
		const revPrompt = [
			`You are Rev-Template in ${workDir}. Follow the lattice skill and update YOUR OWN per-agent DAG at every step:`,
			`1) Load premade template: \`lattice dag use code-review --json\`.`,
			`2) Inspect ${workDir}/auth.mjs. Mark scope, correctness, and tests passed via \`lattice dag batch "pass:scope=Inspected auth.mjs,pass:correctness=Exports verifyToken,pass:tests=Baseline checked"\`.`,
			`3) Mark security FAILED because verifyToken uses non-constant-time \`==\` and lacks crypto.timingSafeEqual + empty-token guard: \`lattice dag fail security "Timing-unsafe == and missing empty check"\`.`,
			`4) Trigger rework: \`lattice dag rework security "Use crypto.timingSafeEqual + reject empty strings" --rerun verdict\`.`,
			`5) Start \`security#2\`, fix ${workDir}/auth.mjs using crypto.timingSafeEqual + non-empty string checks, syntax-check it with \`node --check ${workDir}/auth.mjs\`, then mark both \`security#2\` and \`verdict#2\` passed with concise results.`,
			`Reply in 2 lines with final DAG progress and fix summary.`
		].join(' ')

		const buildPrompt = [
			`You are Custom-Builder in ${workDir}. Follow the lattice skill and build YOUR OWN custom DAG on your blank pane DAG:`,
			`1) Declare your DAG: \`lattice dag set "LRU Cache" "design:API design,impl:Build lru.mjs>design,test:Unit tests>impl"\`.`,
			`2) Execute each step updating your DAG (\`start\` then \`pass <node> "<output>"\`): write ${workDir}/lru.mjs (export class LRUCache with get/set/delete/size & max capacity) and ${workDir}/lru.test.mjs (node:test covering eviction, recency refresh, delete), and run \`node --test ${workDir}/lru.test.mjs\`.`,
			`3) Ensure all 3 DAG nodes are marked \`pass\` with concise result summaries.`,
			`Reply in 2 lines with DAG status and test pass count.`
		].join(' ')

		const [revRes, buildRes] = await Promise.all([
			cliJsonAsync('ask', 'Rev-Template', revPrompt, '--timeout', '210000'),
			cliJsonAsync('ask', 'Custom-Builder', buildPrompt, '--timeout', '210000')
		])
		console.log(`\n[Timed Prompt 1: Rev-Template (${(revRes.duration_ms / 1000).toFixed(1)}s, ok=${revRes.ok})]:\n${revRes.reply}`)
		console.log(`\n[Timed Prompt 2: Custom-Builder (${(buildRes.duration_ms / 1000).toFixed(1)}s, ok=${buildRes.ok})]:\n${buildRes.reply}`)

		// Timed Prompt 3: Clone-Verifier clones Custom-Builder's DAG onto its own blank DAG and executes an independent verification!
		const clonePrompt = [
			`You are Clone-Verifier in ${workDir}.`,
			`1) Clone Custom-Builder's DAG onto YOUR OWN pane DAG: \`lattice dag clone custom --json\`.`,
			`2) Run \`node --test ${workDir}/lru.test.mjs\` and inspect ${workDir}/lru.mjs.`,
			`3) Mark all cloned nodes in your own DAG passed using \`lattice dag batch\` with concise verification outputs.`,
			`Reply in 2 lines with your DAG status and test result.`
		].join(' ')
		const cloneRes = await cliJsonAsync('ask', 'Clone-Verifier', clonePrompt, '--timeout', '150000')
		console.log(`\n[Timed Prompt 3: Clone-Verifier (${(cloneRes.duration_ms / 1000).toFixed(1)}s, ok=${cloneRes.ok})]:\n${cloneRes.reply}`)
		console.log(`\nTotal 3-agent parallel workflow time: ${((performance.now() - tRun0) / 1000).toFixed(1)}s`)

		// Print all 3 live per-agent DAGs!
		console.log('\n=== FLEET PER-AGENT DAGS ===')
		console.log(cli('dag', 'list'))
		console.log('\n--- Rev-Template DAG ---\n' + cli('dag', 'status', '-t', 'rev'))
		console.log('\n--- Custom-Builder DAG ---\n' + cli('dag', 'status', '-t', 'custom'))
		console.log('\n--- Clone-Verifier DAG ---\n' + cli('dag', 'status', '-t', 'clone'))

		// Independent verification of produced artifacts on disk!
		console.log('\n=== INDEPENDENT ARTIFACT VERIFICATION ===')
		const authCode = fs.readFileSync(path.join(workDir, 'auth.mjs'), 'utf8')
		console.log('auth.mjs uses timingSafeEqual:', /timingSafeEqual/.test(authCode))
		if (fs.existsSync(path.join(workDir, 'lru.test.mjs'))) {
			const testOut = execFileSync('node', ['--test', path.join(workDir, 'lru.test.mjs')], { encoding: 'utf8', timeout: 15000 })
			console.log('lru.test.mjs:\n' + testOut.slice(-260))
		}

		// Optional live WebUI screenshot capture of Rev-Template's real OpenCode rework DAG!
		if (outDir) {
			fs.mkdirSync(outDir, { recursive: true })
			const AB = '/usr/local/bin/agent-browser'
			const S = 'live-swarm-shot'
			try {
				execFileSync(AB, ['--session', S, 'set', 'viewport', '1440', '900'])
				execFileSync(AB, ['--session', S, 'open', 'http://127.0.0.1:3478'])
				execFileSync(AB, ['--session', S, 'wait', '1200'])
				execFileSync(AB, ['--session', S, 'eval', `(() => { const b = Array.from(document.querySelectorAll('button')).find(x => x.textContent?.includes('${wsName}')); b?.click(); })()`])
				execFileSync(AB, ['--session', S, 'wait', '350'])
				execFileSync(AB, ['--session', S, 'click', '[data-tab-layer-active="true"] [data-pane-dag-toggle]'])
				execFileSync(AB, ['--session', S, 'wait', '350'])
				execFileSync(AB, ['--session', S, 'click', '[data-tab-layer-active="true"] [data-dag-node="security#2"]'])
				execFileSync(AB, ['--session', S, 'wait', '250'])
				execFileSync(AB, ['--session', S, 'screenshot', path.join(outDir, 'live-opencode-rework-dag.png')])
			} finally {
				try { execFileSync(AB, ['--session', S, 'close'], { stdio: 'ignore' }) } catch {}
			}
		}

		// Timed Debrief Prompts IN PARALLEL on all 3 OpenCode agents!
		console.log('\n=== DIRECT OPENCODE AGENT DEBRIEFS ===')
		const debriefQ = 'Honest 3-bullet debrief: Any friction, slowness, confusing flags, or bugs with `lattice dag` (set/use/clone/rework/pass/fail/batch) or SKILL.md? What one improvement would help agents most?'
		const [d1, d2, d3] = await Promise.all([
			cliJsonAsync('ask', 'Rev-Template', debriefQ, '--timeout', '60000'),
			cliJsonAsync('ask', 'Custom-Builder', debriefQ, '--timeout', '60000'),
			cliJsonAsync('ask', 'Clone-Verifier', debriefQ, '--timeout', '60000')
		])
		console.log('REV-TEMPLATE DEBRIEF:\n' + d1.reply)
		console.log('\nCUSTOM-BUILDER DEBRIEF:\n' + d2.reply)
		console.log('\nCLONE-VERIFIER DEBRIEF:\n' + d3.reply)
	} finally {
		try {
			cli('workspace', 'close', wsName, '--force')
		} catch {
			/* ignore */
		}
		fs.rmSync(workDir, { recursive: true, force: true })
	}
}

;(async () => {
	if (scaleCount > 0) await runSwarmedScale(scaleCount)
	if (runLive) await runLiveTimedOpenCodeSwarm()
})().catch((err) => {
	console.error('SWARM TEST FAILED:', err)
	process.exitCode = 1
})
