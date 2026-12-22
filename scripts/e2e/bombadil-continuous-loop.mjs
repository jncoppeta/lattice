#!/usr/bin/env node
/**
 * Continuous Bombadil Web UI Fuzzer Loop
 *
 * Repeatedly drives real `bombadil browser test` against the live Lattice Web UI
 * (`http://127.0.0.1:3478`) while Enterprise Swarm loops are executing — clicking every
 * button, link, tab, dropdown, modal, and submenu to uncover server errors (HTTP 5xx),
 * uncaught exceptions, console errors, and UI crashes.
 *
 * Usage:
 *   node scripts/e2e/bombadil-continuous-loop.mjs \
 *     --url http://127.0.0.1:3478 \
 *     --stop-file /tmp/bombadil_loop1.stop \
 *     --slice-secs 35 \
 *     --out-dir /path/to/scratch/bombadil_loop1 \
 *     --summary-out /path/to/scratch/bombadil_loop1.json
 */
import { execFileSync, spawn } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'

const argv = process.argv.slice(2)
const argVal = (flag, def) => {
	const i = argv.indexOf(flag)
	return i >= 0 && i + 1 < argv.length ? argv[i + 1] : def
}
const URL_ORIGIN = argVal('--url', 'http://127.0.0.1:3478')
const SPEC_FILE = argVal('--spec', path.join(path.dirname(new URL(import.meta.url).pathname), 'bombadil-lattice-spec.ts'))
const STOP_FILE = argVal('--stop-file', '/tmp/bombadil.stop')
const SLICE_SECS = Number(argVal('--slice-secs', '35'))
const MAX_SLICES = Number(argVal('--max-slices', '20'))
const OUT_DIR = argVal('--out-dir', '/tmp/bombadil-traces')
const SUMMARY_OUT = argVal('--summary-out', '/tmp/bombadil-summary.json')

fs.mkdirSync(OUT_DIR, { recursive: true })

function runBombadilSlice(sliceIdx, tracePath) {
	return new Promise((resolve) => {
		const args = [
			'browser',
			'test',
			'--headless',
			'--width',
			'1440',
			'--height',
			'900',
			'--instrument-javascript',
			'',
			'--time-limit',
			`${SLICE_SECS}s`,
			'--output-path',
			tracePath,
			'--output-path-overwrite',
			URL_ORIGIN,
			...(SPEC_FILE && fs.existsSync(SPEC_FILE) ? [SPEC_FILE] : [])
		]
		const proc = spawn('bombadil', args, { stdio: ['ignore', 'pipe', 'pipe'] })
		let out = ''
		let err = ''
		proc.stdout.on('data', (d) => { out += d.toString('utf8') })
		proc.stderr.on('data', (d) => { err += d.toString('utf8') })

		// Watch stop file so we terminate cleanly when the swarm loop finishes
		const stopCheck = setInterval(() => {
			if (fs.existsSync(STOP_FILE)) {
				clearInterval(stopCheck)
				try { proc.kill('SIGINT') } catch {}
			}
		}, 1000)

		proc.on('close', (code) => {
			clearInterval(stopCheck)
			resolve({ slice: sliceIdx, code, stdout: out, stderr: err, tracePath })
		})
	})
}

function inspectTrace(tracePath) {
	const stats = {
		states: 0,
		clicks: 0,
		reloads: 0,
		types: 0,
		unique_targets: new Set(),
		violations: [],
		http_server_errors: [],
		console_errors: [],
		uncaught_exceptions: []
	}
	if (!fs.existsSync(tracePath)) return stats
	let raw = ''
	try {
		raw = execFileSync('bombadil', ['trace', '--json', tracePath], {
			encoding: 'utf8',
			maxBuffer: 128 * 1024 * 1024
		})
	} catch {
		return stats
	}
	for (const line of raw.split('\n')) {
		if (!line.trim()) continue
		let s
		try { s = JSON.parse(line) } catch { continue }
		stats.states += 1
		const act = s.metadata?.action
		if (act === 'Reload') stats.reloads += 1
		else if (act?.Click) {
			stats.clicks += 1
			const fp = act.Click.fingerprint || {}
			const lbl = fp.accessible_name || fp.text_content || `${fp.tag || 'el'}@${Math.round(act.Click.point?.x || 0)},${Math.round(act.Click.point?.y || 0)}`
			if (lbl) stats.unique_targets.add(String(lbl).slice(0, 60))
		} else if (act?.TypeText) {
			stats.types += 1
		}
		const viols = s.metadata?.violations || s.metadata?.state?.violations || []
		for (const v of viols) {
			const name = String(v.name || 'unknown')
			const vStr = JSON.stringify(v)
			const entry = {
				state: s.index,
				name,
				action: act,
				detail: vStr.slice(0, 500)
			}
			stats.violations.push(entry)
			if (/http|status|50\d|server/i.test(name) || /"status":\s*5\d\d/.test(vStr)) {
				stats.http_server_errors.push(entry)
			}
			if (/console/i.test(name)) stats.console_errors.push(entry)
			if (/exception|uncaught/i.test(name)) stats.uncaught_exceptions.push(entry)
		}
	}
	return stats
}

;(async () => {
	const startedAt = new Date().toISOString()
	const slices = []
	let totalStates = 0
	let totalClicks = 0
	let totalViolations = 0
	const allUniqueTargets = new Set()
	const allViolations = []
	const allHttp5xx = []
	const allConsoleErrs = []
	const allUncaught = []

	for (let i = 1; i <= MAX_SLICES; i++) {
		if (fs.existsSync(STOP_FILE)) break
		const tracePath = path.join(OUT_DIR, `slice-${i}.bin`)
		console.log(`[bombadil] starting slice ${i} (${SLICE_SECS}s) -> ${tracePath}`)
		const res = await runBombadilSlice(i, tracePath)
		const st = inspectTrace(tracePath)
		totalStates += st.states
		totalClicks += st.clicks
		totalViolations += st.violations.length
		for (const t of st.unique_targets) allUniqueTargets.add(t)
		for (const v of st.violations) allViolations.push({ slice: i, ...v })
		for (const v of st.http_server_errors) allHttp5xx.push({ slice: i, ...v })
		for (const v of st.console_errors) allConsoleErrs.push({ slice: i, ...v })
		for (const v of st.uncaught_exceptions) allUncaught.push({ slice: i, ...v })
		// Keep trace file if it found any violations; otherwise remove to save disk space
		if (st.violations.length === 0 && fs.existsSync(tracePath)) {
			try { fs.unlinkSync(tracePath) } catch {}
		}
		const sliceSummary = {
			slice: i,
			states: st.states,
			clicks: st.clicks,
			unique_targets: st.unique_targets.size,
			violations: st.violations.length,
			http_5xx: st.http_server_errors.length,
			console_errors: st.console_errors.length,
			uncaught_exceptions: st.uncaught_exceptions.length,
			kept_trace: st.violations.length > 0 ? tracePath : null
		}
		slices.push(sliceSummary)
		console.log(`[bombadil] slice ${i} done:`, JSON.stringify(sliceSummary))
		if (fs.existsSync(STOP_FILE)) break
	}

	const summary = {
		started_at: startedAt,
		finished_at: new Date().toISOString(),
		url: URL_ORIGIN,
		slices_completed: slices.length,
		total_states: totalStates,
		total_clicks: totalClicks,
		unique_ui_targets_clicked: allUniqueTargets.size,
		sample_targets_clicked: [...allUniqueTargets].slice(0, 40),
		total_violations: totalViolations,
		http_server_errors: allHttp5xx.length,
		console_errors: allConsoleErrs.length,
		uncaught_exceptions: allUncaught.length,
		violation_samples: allViolations.slice(0, 25),
		slices
	}
	fs.writeFileSync(SUMMARY_OUT, JSON.stringify(summary, null, 2))
	console.log(`[bombadil] summary written -> ${SUMMARY_OUT} (states=${totalStates} clicks=${totalClicks} targets=${allUniqueTargets.size} violations=${totalViolations} http5xx=${allHttp5xx.length})`)
	process.exit(0)
})()
