#!/usr/bin/env node
/**
 * Recorded Desktop (1280x800) + Mobile (390x844) Multi-User Chaos & Performance Suite.
 *
 * Exercises starting/stopping agents, workspaces, tabs, splits, moves, reorders,
 * renames, live DAGs, File Explorer, Watch/Loop modal + pane-close auto-stop,
 * sidebar collapse, light/dark toggles, rapid button mashing, and multi-user
 * view isolation while recording video + full PerformanceObserver telemetry.
 */

import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import { createRequire } from 'node:module'
import os from 'node:os'
import path from 'node:path'

const require = createRequire(import.meta.url)
const { chromium } = require('/tmp/mcp-refresh/node_modules/playwright-core')

const CLI = path.join(os.homedir(), '.local/bin/lattice')
const BASE_URL = process.env.LATTICE_UI_URL || 'http://127.0.0.1:7330'
const OUT_DIR = process.argv[2] || `/tmp/lattice-chaos-${Date.now().toString(36)}`
fs.mkdirSync(OUT_DIR, { recursive: true })

const runCli = (args) => execFileSync(CLI, args, { encoding: 'utf8' }).trim()
const runCliJson = (args) => JSON.parse(runCli(['--json', ...args]))
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const pct = (arr, p) => {
	if (!arr.length) return 0
	const s = [...arr].sort((a, b) => a - b)
	return Number(s[Math.min(s.length - 1, Math.floor((s.length - 1) * p))].toFixed(2))
}

async function attachTelemetry(page, label) {
	const telemetry = {
		label,
		consoleErrors: [],
		pageErrors: [],
		failedRequests: [],
		wsErrors: [],
		longTasks: [],
		cls: 0
	}
	page.on('console', (m) => {
		if (m.type() === 'error') telemetry.consoleErrors.push(m.text())
	})
	page.on('pageerror', (e) => telemetry.pageErrors.push(String(e?.message || e)))
	page.on('requestfailed', (req) => {
		const errText = req.failure()?.errorText || ''
		// Ignore aborted navigation/prefetch cancellations
		if (!/ERR_ABORTED/i.test(errText)) {
			telemetry.failedRequests.push(`${req.method()} ${req.url()} -> ${errText}`)
		}
	})
	await page.addInitScript(() => {
		window.__chaosMetrics = { longTasks: [], cls: 0 }
		try {
			new PerformanceObserver((list) => {
				for (const e of list.getEntries()) {
					window.__chaosMetrics.longTasks.push({ dur: Math.round(e.duration), start: Math.round(e.startTime) })
				}
			}).observe({ entryTypes: ['longtask'] })
		} catch {}
		try {
			new PerformanceObserver((list) => {
				for (const e of list.getEntries()) {
					if (!e.hadRecentInput) window.__chaosMetrics.cls += e.value
				}
			}).observe({ type: 'layout-shift', buffered: true })
		} catch {}
	})
	return telemetry
}

async function collectPerf(page, telemetry) {
	const m = await page.evaluate(() => window.__chaosMetrics || { longTasks: [], cls: 0 })
	telemetry.longTasks = m.longTasks || []
	telemetry.cls = Number((m.cls || 0).toFixed(4))
	return telemetry
}

async function checkVisibleTerminalHasContent(page) {
	return page.evaluate(() => {
		const panes = Array.from(document.querySelectorAll('[data-pane-target]')).filter((el) => {
			const r = el.getBoundingClientRect()
			return r.width > 50 && r.height > 50
		})
		const canvases = Array.from(document.querySelectorAll('.xterm-screen canvas')).filter((el) => {
			const r = el.getBoundingClientRect()
			return r.width > 40 && r.height > 40
		})
		return { visiblePanes: panes.length, visibleCanvases: canvases.length }
	})
}

async function main() {
	const createdWorkspaces = []
	const createdWatches = []
	const timings = {
		wsOpenMs: [],
		tabOpenMs: [],
		splitMs: [],
		moveMs: [],
		renameMs: [],
		tabSwitchPaintMs: [],
		dagToggleMs: [],
		explorerToggleMs: [],
		themeToggleMs: [],
		sidebarToggleMs: [],
		watchModalMs: []
	}
	const flakes = []

	const chromeCandidates = [
		process.env.CHROME_PATH,
		...fs
			.readdirSync(path.join(os.homedir(), '.agent-browser/browsers'))
			.map((d) => path.join(os.homedir(), '.agent-browser/browsers', d, 'chrome-linux64', 'chrome')),
		'/usr/bin/chromium',
		'/usr/bin/google-chrome'
	].filter((p) => p && fs.existsSync(p))
	const browser = await chromium.launch({
		headless: true,
		...(chromeCandidates[0] ? { executablePath: chromeCandidates[0] } : {})
	})
	const desktopCtx = await browser.newContext({
		viewport: { width: 1280, height: 800 },
		recordVideo: { dir: OUT_DIR, size: { width: 1280, height: 800 } }
	})
	const mobileCtx = await browser.newContext({
		viewport: { width: 390, height: 844 },
		hasTouch: true,
		isMobile: true,
		recordVideo: { dir: OUT_DIR, size: { width: 390, height: 844 } }
	})

	const desktop = await desktopCtx.newPage()
	const mobile = await mobileCtx.newPage()
	const dt = await attachTelemetry(desktop, 'desktop')
	const mt = await attachTelemetry(mobile, 'mobile')

	try {
		await Promise.all([
			desktop.goto(BASE_URL, { waitUntil: 'networkidle' }),
			mobile.goto(BASE_URL, { waitUntil: 'networkidle' })
		])
		await desktop.waitForSelector('[data-sidebar-toggle]', { timeout: 10000 })
		await mobile.waitForSelector('[data-sidebar-toggle]', { timeout: 10000 })

		// ── 1. Spawn workspaces, live OpenCode agent, tabs, and 2x2 splits ───
		let t0 = performance.now()
		const wsA = runCliJson(['workspace', 'open', 'chaos-alpha', '--label', 'Alpha-Shell'])
		timings.wsOpenMs.push(performance.now() - t0)
		createdWorkspaces.push(wsA.workspace_id)

		t0 = performance.now()
		const wsB = runCliJson(['workspace', 'open', 'chaos-beta', '--program', 'opencode', '--label', 'Beta-OC', '--wait-ready'])
		timings.wsOpenMs.push(performance.now() - t0)
		createdWorkspaces.push(wsB.workspace_id)

		t0 = performance.now()
		const tabA2 = runCliJson(['tab', 'open', wsA.workspace_id, '--name', 'SplitLab', '--program', 'sh'])
		timings.tabOpenMs.push(performance.now() - t0)

		t0 = performance.now()
		const splitH = runCliJson(['pane', 'split', tabA2.target, '--direction', 'right', '--program', 'sh'])
		timings.splitMs.push(performance.now() - t0)

		t0 = performance.now()
		const splitV = runCliJson(['pane', 'split', tabA2.target, '--direction', 'down', '--program', 'sh'])
		timings.splitMs.push(performance.now() - t0)

		t0 = performance.now()
		const split4 = runCliJson(['pane', 'split', splitH.target, '--direction', 'down', '--program', 'sh'])
		timings.splitMs.push(performance.now() - t0)

		// Resize, swap, move pane & tab, rename workspace/tab/pane
		t0 = performance.now()
		runCliJson(['tab', 'layout', `${wsA.workspace_id}:${tabA2.tab_id}`, '--col', '0.62', '--row', '0.45'])
		runCliJson(['pane', 'swap', tabA2.target, splitH.target])
		runCliJson(['pane', 'move', split4.target, '--to-workspace', wsB.workspace_id])
		timings.moveMs.push(performance.now() - t0)

		t0 = performance.now()
		runCliJson(['workspace', 'rename', wsA.workspace_id, 'chaos-alpha-ren'])
		runCliJson(['tab', 'rename', `${wsA.workspace_id}:${tabA2.tab_id}`, 'SplitLab-Ren'])
		runCliJson(['pane', 'rename', tabA2.target, 'Primary-Chaos'])
		timings.renameMs.push(performance.now() - t0)

		// Verify instant rename propagation on BOTH Desktop & Mobile without reload!
		await sleep(350)
		const deskText = await desktop.evaluate(() => document.body.innerText)
		if (!deskText.includes('chaos-alpha-ren') || !deskText.includes('SplitLab-Ren')) {
			flakes.push('Desktop missed live workspace/tab rename push')
		}

		// ── 2. Load live DAG + rework on Beta-OC + attach timed Watch loop ───
		runCli(['dag', 'use', 'code-review', '-t', wsB.seat_id])
		runCli(['dag', 'batch', 'start:scope,pass:scope=mapped 4 files,start:security,fail:security=missing timingSafeEqual', '-t', wsB.seat_id])
		runCli(['dag', 'rework', 'security', 'use timingSafeEqual', '--rerun', 'auto', '-t', wsB.seat_id])

		const wId = 'chaos-watch-1'
		createdWatches.push(wId)
		runCliJson([
			'watch', 'start', wsB.seat_id,
			'--id', wId,
			'--goal', 'Complete code review DAG',
			'--message', 'Advance next ready DAG node',
			'--interval', '5m',
			'--no-initial-tick',
			'--until-dag-done'
		])

		// ── 3. Desktop: click tabs, DAG viewer, node click, Explorer mutual exclusion, WatchModal, Sidebar, Theme ──
		// Focus Beta-OC workspace/tab on Desktop while Mobile stays on another tab!
		const betaTabBtn = desktop.locator('aside button', { hasText: 'Beta-OC' }).first()
		if (await betaTabBtn.count()) {
			const ts = performance.now()
			await betaTabBtn.click()
			await desktop.waitForSelector('[data-pane-watch-pill]', { timeout: 5000 }).catch(() => {
				flakes.push('Desktop [data-pane-watch-pill] did not appear on watched Beta-OC pane')
			})
			timings.tabSwitchPaintMs.push(performance.now() - ts)
		} else {
			flakes.push('Desktop sidebar did not render Beta-OC tab button')
		}

		// Rapidly toggle DAG <-> File Explorer 6 times & verify mutual exclusion!
		for (let i = 0; i < 6; i++) {
			const td = performance.now()
			const dagBtn = desktop.locator('[data-pane-dag-toggle]:visible').first()
			await dagBtn.click()
			await sleep(160)
			timings.dagToggleMs.push(performance.now() - td)

			if (i === 0) {
				// Click a DAG node to open bottom inspector drawer, then click again to close
				const nodeBtn = desktop.locator('[data-dag-node]:visible').first()
				if (await nodeBtn.count()) {
					await nodeBtn.click()
					await sleep(140)
					const drawerCount = await desktop.locator('[data-dag-node-inspector]:visible').count()
					if (drawerCount === 0) flakes.push('Desktop DAG node click did not open inspector drawer')
					await nodeBtn.click()
					await sleep(120)
				} else {
					flakes.push('Desktop DAG view rendered 0 nodes for code-review DAG')
				}
			}

			const te = performance.now()
			const expBtn = desktop.locator('[data-pane-explorer-toggle]:visible').first()
			await expBtn.click()
			await sleep(180)
			timings.explorerToggleMs.push(performance.now() - te)

			const bothOpen = await desktop.evaluate(() => {
				const d = Array.from(document.querySelectorAll('[data-pane-dag-view]')).some((el) => el.getBoundingClientRect().width > 10)
				const e = Array.from(document.querySelectorAll('[data-file-explorer]')).some((el) => el.getBoundingClientRect().width > 10)
				return Boolean(d && e)
			})
			if (bothOpen) flakes.push(`Desktop DAG and File Explorer overlapped on cycle ${i}`)
		}
		// Close explorer
		if (await desktop.locator('[data-file-explorer]:visible').count()) {
			await desktop.locator('[data-pane-explorer-toggle]:visible').first().click()
		}

		// Open WatchModal via pane pill, toggle per-watch ON/OFF and global ON/OFF, inspect logs, close
		t0 = performance.now()
		const pill = desktop.locator('[data-pane-watch-pill]:visible').first()
		if (await pill.count()) {
			await pill.click()
			await desktop.waitForSelector('[data-watch-modal]', { timeout: 5000 })
			timings.watchModalMs.push(performance.now() - t0)
			await desktop.click(`[data-watch-toggle="${wId}"]`)
			await sleep(180)
			await desktop.click(`[data-watch-toggle="${wId}"]`)
			await sleep(180)
			await desktop.click('[data-watch-global-toggle]')
			await sleep(180)
			await desktop.click('[data-watch-global-toggle]')
			await sleep(180)
			await desktop.keyboard.press('Escape')
			await desktop.waitForSelector('[data-watch-modal]', { state: 'detached', timeout: 3000 }).catch(() => {
				flakes.push('WatchModal failed to close on Escape')
			})
		}

		// Test Sidebar collapse/expand 6x & measure vertical button drift (must be 0px!)
		const toggleYs = new Set()
		for (let i = 0; i < 6; i++) {
			const ts = performance.now()
			const rectBefore = await desktop.locator('[data-sidebar-toggle]').first().boundingBox()
			if (rectBefore) toggleYs.add(Math.round(rectBefore.y))
			await desktop.click('[data-sidebar-toggle]')
			await sleep(260)
			const rectAfter = await desktop.locator('[data-sidebar-toggle]').first().boundingBox()
			if (rectAfter) toggleYs.add(Math.round(rectAfter.y))
			timings.sidebarToggleMs.push(performance.now() - ts)
		}
		if (toggleYs.size > 1) {
			flakes.push(`Desktop sidebar toggle Y drifted across collapse/expand: ${Array.from(toggleYs).join(',')}`)
		}

		// Theme Light/Dark rapid toggle 6x!
		for (let i = 0; i < 6; i++) {
			const tt = performance.now()
			await desktop.click('[data-theme-toggle]')
			await sleep(140)
			timings.themeToggleMs.push(performance.now() - tt)
		}
		// Ensure back in dark mode
		const isLight = await desktop.evaluate(() => document.documentElement.classList.contains('light'))
		if (isLight) await desktop.click('[data-theme-toggle]')

		// Open & close CommandPalette, DevicesModal, OpenTunnelModal rapidly
		await desktop.keyboard.press('Control+k')
		await sleep(180)
		await desktop.keyboard.press('Escape')
		await sleep(140)
		await desktop.locator('button[aria-label="Viewers and enrolled devices"]').first().click()
		await sleep(220)
		await desktop.keyboard.press('Escape')
		await sleep(140)
		await desktop.locator('button[aria-label="Add computer"]').first().click()
		await sleep(220)
		await desktop.keyboard.press('Escape')
		await sleep(140)

		// ── 4. Rapid 16-hop tab bouncing on Desktop + Mobile simultaneously ──
		const sidebarTabs = await desktop.locator('aside button').all()
		const clickableLabels = ['Alpha-Shell', 'SplitLab-Ren', 'Beta-OC', 'OpenCode', 'shell']
		let blankHits = 0
		for (let hop = 0; hop < 16; hop++) {
			const pick = clickableLabels[hop % clickableLabels.length]
			const btn = desktop.locator('aside button', { hasText: pick }).first()
			if (await btn.count()) {
				const ts = performance.now()
				await btn.click()
				await desktop.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))))
				timings.tabSwitchPaintMs.push(performance.now() - ts)
				const vis = await checkVisibleTerminalHasContent(desktop)
				if (vis.visiblePanes === 0) blankHits += 1
			}
			// Every 4th hop, interact on Mobile too (open burger menu twice, toggle DAG full-pane on mobile!)
			if (hop === 4) {
				await mobile.locator('[data-pane-dag-toggle]:visible').first().click().catch(() => {})
				await sleep(240)
				const mobFull = await mobile.locator('[data-pane-dag-mobile-full]:visible').count()
				if (mobFull === 0) {
					flakes.push('Mobile DAG view missing [data-pane-dag-mobile-full]')
				}
				await mobile.locator('[data-pane-explorer-toggle]:visible').first().click().catch(() => {})
				await sleep(220)
				// Mutual exclusion on mobile too
				if ((await mobile.locator('[data-pane-dag-mobile-full]:visible').count()) > 0) {
					flakes.push('Mobile DAG stayed open after clicking File Explorer')
				}
				await mobile.locator('[data-pane-explorer-toggle]:visible').first().click().catch(() => {})
				await sleep(180)
			}
			if (hop === 8) {
				// Test mobile burger menu open -> click again closes cleanly (no flicker)
				const burger = mobile.locator('button[aria-label="Pane menu"]:visible').first()
				if (await burger.count()) {
					await burger.click()
					await sleep(150)
					const openCount = await mobile.locator('[role="menu"]:visible').count()
					await burger.click()
					await sleep(150)
					const closedCount = await mobile.locator('[role="menu"]:visible').count()
					if (openCount === 0 || closedCount > 0) {
						flakes.push(`Mobile burger menu toggle flaky: open=${openCount}, afterSecondClick=${closedCount}`)
					}
				}
			}
			if (hop === 12) {
				// Test typing + Enter in Alpha-Shell on Desktop (verifying zero Enter freeze!)
				const alphaBtn = desktop.locator('aside button', { hasText: 'Alpha-Shell' }).first()
				if (await alphaBtn.count()) {
					await alphaBtn.click()
					await sleep(220)
					await desktop.locator('.xterm:visible').first().click({ force: true })
					await desktop.keyboard.type('echo CHAOS_ENTER_OK', { delay: 12 })
					await desktop.keyboard.press('Enter')
					await sleep(300)
					const scr = runCli(['read', wsA.seat_id, '--lines', '15'])
					if (!scr.includes('CHAOS_ENTER_OK')) {
						flakes.push('Typing + Enter into Alpha-Shell did not execute CHAOS_ENTER_OK')
					}
				}
			}
		}
		if (blankHits > 0) flakes.push(`Desktop had ${blankHits}/16 blank visible panes during rapid tab bounce`)

		// ── 5. Close watched workspace -> verify Watch auto-stops & UI pill disappears! ──
		runCliJson(['workspace', 'close', wsB.workspace_id, '--force'])
		createdWorkspaces.splice(createdWorkspaces.indexOf(wsB.workspace_id), 1)
		await sleep(300)
		const watchAfterClose = runCliJson(['watch', 'status', wId]).watch
		if (watchAfterClose.status !== 'stopped' || watchAfterClose.stopped_reason !== 'target pane closed') {
			flakes.push(`Watch did not auto-stop on Beta-OC close: ${JSON.stringify(watchAfterClose)}`)
		}
		// Close remaining chaos workspace
		runCliJson(['workspace', 'close', wsA.workspace_id, '--force'])
		createdWorkspaces.splice(createdWorkspaces.indexOf(wsA.workspace_id), 1)
		await sleep(300)

		// Clean up test watch record
		runCliJson(['watch', 'rm', wId])
		createdWatches.length = 0

		// Verify 0 leftover .dag.json files for closed chaos seats
		const dagsDir = path.join(os.homedir(), '.local/share/lattice/dags')
		const leftoverDags = [wsA.seat_id, wsB.seat_id, tabA2.seat_id, splitH.seat_id, splitV.seat_id, split4.seat_id].filter((s) =>
			fs.existsSync(path.join(dagsDir, `${s}.dag.json`))
		)
		if (leftoverDags.length > 0) {
			flakes.push(`Leftover .dag.json files after workspace close: ${leftoverDags.join(',')}`)
		}

		await collectPerf(desktop, dt)
		await collectPerf(mobile, mt)

		// Save video paths before closing contexts
		const desktopVideo = await desktop.video()?.path()
		const mobileVideo = await mobile.video()?.path()
		await desktopCtx.close()
		await mobileCtx.close()
		await browser.close()

		const report = {
			outDir: OUT_DIR,
			videos: { desktop: desktopVideo, mobile: mobileVideo },
			flakes,
			timings: {
				wsOpenMs: timings.wsOpenMs.map((n) => Number(n.toFixed(1))),
				tabOpenMs: timings.tabOpenMs.map((n) => Number(n.toFixed(1))),
				splitMs: timings.splitMs.map((n) => Number(n.toFixed(1))),
				moveMs: timings.moveMs.map((n) => Number(n.toFixed(1))),
				renameMs: timings.renameMs.map((n) => Number(n.toFixed(1))),
				tabSwitchPaint_p50: pct(timings.tabSwitchPaintMs, 0.5),
				tabSwitchPaint_p95: pct(timings.tabSwitchPaintMs, 0.95),
				tabSwitchPaint_max: pct(timings.tabSwitchPaintMs, 1),
				dagToggle_p50: pct(timings.dagToggleMs, 0.5),
				explorerToggle_p50: pct(timings.explorerToggleMs, 0.5),
				themeToggle_p50: pct(timings.themeToggleMs, 0.5),
				sidebarToggle_p50: pct(timings.sidebarToggleMs, 0.5),
				watchModalMs: timings.watchModalMs.map((n) => Number(n.toFixed(1)))
			},
			desktop: {
				consoleErrors: dt.consoleErrors,
				pageErrors: dt.pageErrors,
				failedRequests: dt.failedRequests,
				longTaskCount: dt.longTasks.length,
				maxLongTaskMs: dt.longTasks.reduce((m, x) => Math.max(m, x.dur), 0),
				cls: dt.cls
			},
			mobile: {
				consoleErrors: mt.consoleErrors,
				pageErrors: mt.pageErrors,
				failedRequests: mt.failedRequests,
				longTaskCount: mt.longTasks.length,
				maxLongTaskMs: mt.longTasks.reduce((m, x) => Math.max(m, x.dur), 0),
				cls: mt.cls
			}
		}
		fs.writeFileSync(path.join(OUT_DIR, 'report.json'), JSON.stringify(report, null, 2))
		console.log(JSON.stringify(report, null, 2))
	} finally {
		for (const wsId of createdWorkspaces) {
			try { runCli(['workspace', 'close', wsId, '--force']) } catch {}
		}
		for (const wid of createdWatches) {
			try { runCli(['watch', 'rm', wid]) } catch {}
		}
		try { await browser.close() } catch {}
	}
}

main().catch((err) => {
	console.error(err)
	process.exit(1)
})
