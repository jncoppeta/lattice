#!/usr/bin/env node
/**
 * Continuous 4-Host + Web UI Server-Error Monitor
 *
 * Runs alongside the Enterprise Swarm + Bombadil continuous UI fuzzer to detect:
 *   1) ANY HTTP >= 500 responses on lattice-ui (`127.0.0.1:3478`) across local + remote machine proxies
 *   2) ANY JSON-RPC -32603 (Internal Error) across all 4 hosts (`ai-server`, `pop-os`, `aws-node-1`, `aws-node-2`)
 *   3) ANY live `lattice-ui.service` or `lattice.service` journald errors, panics, unhandled rejections, or crashes
 *   4) ANY machine disconnect/flap during heavy Bombadil fuzzing + 84-agent swarm load
 *   5) Remote daemon log panics/errors on `pop-os`, `aws-node-1`, and `aws-node-2`
 *
 * Usage:
 *   node scripts/e2e/server-error-monitor.mjs \
 *     --stop-file /tmp/srvmon_loop1.stop \
 *     --summary-out /path/to/scratch/srvmon_loop1.json
 */
import { execFileSync, spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'

const argv = process.argv.slice(2)
const argVal = (flag, def) => {
	const i = argv.indexOf(flag)
	return i >= 0 && i + 1 < argv.length ? argv[i + 1] : def
}
const UI_PORT = Number(argVal('--port', '3478'))
const STOP_FILE = argVal('--stop-file', '/tmp/srvmon.stop')
const SUMMARY_OUT = argVal('--summary-out', '/tmp/srvmon-summary.json')
const AWS_KEY = argVal('--aws-key', '')
const MIN_MACHINES = Number(argVal('--min-machines', '2'))

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

function httpProbe(method, urlPath, bodyObj = null, timeoutMs = 8000) {
	return new Promise((resolve) => {
		const buf = bodyObj ? Buffer.from(JSON.stringify(bodyObj)) : null
		const headers = buf ? { 'Content-Type': 'application/json', 'Content-Length': buf.length } : {}
		const req = http.request({ host: '127.0.0.1', port: UI_PORT, path: urlPath, method, headers, timeout: timeoutMs }, (res) => {
			const chunks = []
			res.on('data', (c) => chunks.push(c))
			res.on('end', () => {
				const text = Buffer.concat(chunks).toString('utf8')
				let json = null
				try { json = JSON.parse(text) } catch {}
				resolve({ status: res.statusCode || 0, json, text: text.slice(0, 300) })
			})
		})
		req.on('error', (e) => resolve({ status: 0, error: e.message }))
		req.on('timeout', () => { req.destroy(); resolve({ status: 0, error: 'timeout' }) })
		if (buf) req.write(buf)
		req.end()
	})
}

;(async () => {
	const startedAt = new Date().toISOString()
	const journalErrors = []
	const http5xxErrors = []
	const rpcInternalErrors = []
	const machineFlaps = []
	let probeRounds = 0

	// Live journalctl tail for lattice-ui.service & lattice.service
	const jProc = spawn(
		'journalctl',
		['-u', 'lattice-ui.service', '-u', 'lattice.service', '-f', '-n', '0', '--no-pager', '-o', 'short-iso'],
		{ stdio: ['ignore', 'pipe', 'ignore'] }
	)
	let jBuf = ''
	jProc.stdout.on('data', (chunk) => {
		jBuf += chunk.toString('utf8')
		let nl
		while ((nl = jBuf.indexOf('\n')) >= 0) {
			const line = jBuf.slice(0, nl).trim()
			jBuf = jBuf.slice(nl + 1)
			if (!line) continue
			// Catch real server errors, HTTP 5xx, Rust panics, unhandled JS rejections, crashes
			if (
				/panicked at|RUST_BACKTRACE|UnhandledPromiseRejection|uncaughtException|TypeError:|ReferenceError:|RangeError:|HTTP\/1\.[01]" 5\d\d|\b500\b|\b502\b|\b503\b|\b504\b|FATAL|segfault|core dumped|EADDRINUSE/i.test(
					line
				) &&
				!/daemon_ok=true|VIEWER_CONFLICT|409/i.test(line)
			) {
				journalErrors.push(line.slice(0, 350))
			}
		}
	})

	while (!fs.existsSync(STOP_FILE)) {
		probeRounds += 1
		// Probe core Web UI endpoints + all 4 hosts RPC proxies every 2s
		const endpoints = [
			['GET', '/api/health', null],
			['GET', '/api/machines', null],
			['GET', '/api/pane/read?lines=5', null],
			['POST', '/api/rpc', { jsonrpc: '2.0', id: 1, method: 'session.pane.list', params: {} }],
			['POST', '/api/machines/tc1/api/rpc', { jsonrpc: '2.0', id: 1, method: 'session.pane.list', params: {} }],
			['POST', '/api/machines/tc2/api/rpc', { jsonrpc: '2.0', id: 1, method: 'session.pane.list', params: {} }],
			['POST', '/api/machines/tc3/api/rpc', { jsonrpc: '2.0', id: 1, method: 'session.pane.list', params: {} }]
		]
		const results = await Promise.all(endpoints.map(([m, p, b]) => httpProbe(m, p, b)))
		for (let i = 0; i < results.length; i++) {
			const [m, p] = endpoints[i]
			const r = results[i]
			if (r.status >= 500 || r.status === 0) {
				http5xxErrors.push({ ts: new Date().toISOString(), method: m, path: p, status: r.status, err: r.error || r.text })
			}
			if (r.json?.error?.code === -32603) {
				rpcInternalErrors.push({ ts: new Date().toISOString(), path: p, error: r.json.error })
			}
			if (p === '/api/machines' && r.json) {
				const all = [r.json.local, ...(r.json.machines || [])].filter(Boolean)
				const bad = all.filter((x) => !x.daemon_ok || (x.status && x.status !== 'connected'))
				if (all.length < MIN_MACHINES || bad.length > 0) {
					machineFlaps.push({ ts: new Date().toISOString(), count: all.length, bad: bad.map((x) => `${x.name}:${x.status}:${x.daemon_ok}`) })
				}
			}
		}
		await sleep(2000)
	}

	try { jProc.kill('SIGTERM') } catch {}

	// Check remote daemon logs for panics on pop-os, aws-node-1, aws-node-2
	const remotePanics = []
	const checkRemote = (label, sshArgs, logPath) => {
		try {
			const out = execFileSync('ssh', [...sshArgs, `grep -iE "panicked at|RUST_BACKTRACE|fatal|segfault" ${logPath} 2>/dev/null | tail -n 10 || true`], {
				encoding: 'utf8',
				timeout: 8000
			}).trim()
			if (out) remotePanics.push({ host: label, lines: out.split('\n') })
		} catch {}
	}
	checkRemote('pop-os', ['-o', 'BatchMode=yes', 'pop-os-agent'], '/tmp/agent-lattice-run/daemon.log')
	if (AWS_KEY && fs.existsSync(AWS_KEY)) {
		checkRemote('aws-node-1', ['-i', AWS_KEY, '-p', '2222', '-o', 'BatchMode=yes', '-o', 'StrictHostKeyChecking=no', 'ubuntu@100.53.224.80'], '/tmp/lattice-run/daemon.log')
		checkRemote('aws-node-2', ['-i', AWS_KEY, '-p', '2222', '-o', 'BatchMode=yes', '-o', 'StrictHostKeyChecking=no', 'ubuntu@3.238.107.12'], '/tmp/lattice-run/daemon.log')
	}

	const summary = {
		started_at: startedAt,
		finished_at: new Date().toISOString(),
		probe_rounds: probeRounds,
		http_5xx_count: http5xxErrors.length,
		rpc_internal_error_count: rpcInternalErrors.length,
		journal_error_count: journalErrors.length,
		machine_flap_count: machineFlaps.length,
		remote_panic_count: remotePanics.length,
		http_5xx_samples: http5xxErrors.slice(0, 15),
		rpc_internal_error_samples: rpcInternalErrors.slice(0, 15),
		journal_error_samples: journalErrors.slice(0, 20),
		machine_flap_samples: machineFlaps.slice(0, 10),
		remote_panics: remotePanics
	}
	fs.writeFileSync(SUMMARY_OUT, JSON.stringify(summary, null, 2))
	console.log(`[srvmon] summary written -> ${SUMMARY_OUT} (rounds=${probeRounds} http5xx=${http5xxErrors.length} rpc500=${rpcInternalErrors.length} journalErr=${journalErrors.length} flaps=${machineFlaps.length} remotePanics=${remotePanics.length})`)
	process.exit(0)
})()
