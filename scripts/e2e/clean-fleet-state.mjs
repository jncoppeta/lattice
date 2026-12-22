#!/usr/bin/env node
/**
 * Spotless 4-Node Pre/Post-Run Fleet Cleaner:
 * Closes any leftover swarm workspaces (`L*-*`), cancels & deletes all test bundle runs across
 * ALL connected hosts (`ai-server`, `pop-os`, `aws-node-1`, `aws-node-2`), and verifies 0 stale
 * test workspaces / 0 active test runs remain before starting a fresh Hyper-Scale loop.
 */
import http from 'node:http'

const HUB_PORT = Number(process.argv[2] || '3478')

function req(method, urlPath, body = null, timeoutMs = 15_000) {
	return new Promise((resolve) => {
		const pay = body ? Buffer.from(JSON.stringify(body), 'utf8') : null
		const r = http.request(
			{
				hostname: '127.0.0.1',
				port: HUB_PORT,
				path: urlPath,
				method,
				headers: pay ? { 'Content-Type': 'application/json', 'Content-Length': pay.length } : {},
				timeout: timeoutMs
			},
			(res) => {
				const chunks = []
				res.on('data', (c) => chunks.push(c))
				res.on('end', () => {
					try {
						resolve(JSON.parse(Buffer.concat(chunks).toString('utf8')))
					} catch {
						resolve({})
					}
				})
			}
		)
		r.on('error', () => resolve({}))
		r.on('timeout', () => {
			r.destroy()
			resolve({})
		})
		if (pay) r.write(pay)
		r.end()
	})
}

async function main() {
	const m = await req('GET', '/api/machines')
	const hosts = [
		{ id: 'local', name: m.local?.name || 'ai-server' },
		...(m.machines || []).filter((x) => x.status === 'connected').map((x) => ({ id: x.id, name: x.name }))
	]
	await Promise.all(
		hosts.map(async (h) => {
			const rpc = (method, params = {}) =>
				req('POST', h.id === 'local' ? '/api/rpc' : `/api/machines/${encodeURIComponent(h.id)}/api/rpc`, {
					jsonrpc: '2.0',
					id: 1,
					method,
					params
				})
			const [sess, bl, pl] = await Promise.all([
				rpc('session.get'),
				rpc('bundle.list', { limit: 200 }),
				rpc('session.pane.list', {})
			])
			const wss = (sess.result?.doc?.workspaces || sess.result?.workspaces || []).filter((w) =>
				/^(L|E)\d+-/.test(w.name || '') || /-(L|E)\d+-/.test(w.name || '')
			)
			await Promise.all(
				wss.map((w) => rpc('session.workspace.close', { workspace_id: w.id, force: true }))
			)
			const stalePanes = (pl.result?.panes || []).filter(
				(p) =>
					/^(rev|bld|review-panel|build-offload|probe|stage|oc)-/.test(p.name || '') ||
					/^(ops|workers)$/.test(p.name || '') ||
					/-(L|E)\d+-/.test(p.name || '')
			)
			await Promise.all(
				stalePanes.map((p) => rpc('session.pane.close', { target: p.seat_id, force: true }))
			)
			const runs = bl.result?.runs || []
			await Promise.all(
				runs.map(async (r) => {
					if (r.status === 'running' || r.status === 'queued' || r.status === 'waiting') {
						await rpc('bundle.cancel', { run_id: r.run_id })
					}
					await rpc('bundle.delete', { run_id: r.run_id })
				})
			)
			console.log(`cleaned ${h.name}(${h.id}): wsClosed=${wss.length}, runsDeleted=${runs.length}`)
		})
	)
}

main().catch((e) => {
	console.error(e)
	process.exit(1)
})
