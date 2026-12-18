import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import test from 'node:test'
import { conflictErrorMessage, findHostConflict, machineHost } from '../machines-policy.mjs'

test('machines-policy allows same physical host on separate daemon ports while blocking same daemon', () => {
	const existing = [
		{
			id: 's1',
			label: 'ai-server',
			mode: 'ssh',
			ssh: 'jacksonjray@172.16.101.11',
			remote_port: 7330,
			daemon_fingerprint: '/home/user/.local/state/lattice/run|100|2026-12-18T00:00:00Z'
		}
	]

	assert.equal(machineHost(existing[0]), '172.16.101.11:7330')

	// Same host + same port => conflict
	const samePortConflict = findHostConflict(existing, {
		label: 'ai-server-dup',
		mode: 'ssh',
		ssh: 'jacksonjray@172.16.101.11',
		remote_port: 7330
	})
	assert.ok(samePortConflict)
	assert.equal(samePortConflict.reason, 'host')

	// Same physical host + DIFFERENT daemon port & fingerprint => ALLOWED!
	const separatePortCandidate = {
		label: 'ai-server-node2',
		mode: 'ssh',
		ssh: 'jacksonjray@172.16.101.11',
		remote_port: 7332,
		daemon_fingerprint: '/tmp/lattice-node2/run|200|2026-12-18T00:01:00Z'
	}
	assert.equal(findHostConflict(existing, separatePortCandidate), null)

	// Separate port via Tailcat on same physical machine => ALLOWED!
	const separateTailcatCandidate = {
		label: 'ai-server-tc3',
		mode: 'tailcat',
		tailcat: 'tcSeparateDaemonAddr1234567890',
		remote_port: 7333,
		daemon_fingerprint: '/tmp/lattice-node3/run|300|2026-12-18T00:02:00Z'
	}
	assert.equal(findHostConflict(existing, separateTailcatCandidate), null)

	// Tailcat pointing at the SAME daemon fingerprint as SSH => BLOCKED!
	const sameDaemonTailcat = {
		label: 'ai-server-tc-same',
		mode: 'tailcat',
		tailcat: 'tcSameDaemonAddr1234567890',
		remote_port: 7330,
		daemon_fingerprint: existing[0].daemon_fingerprint
	}
	const fpConflict = findHostConflict(existing, sameDaemonTailcat)
	assert.ok(fpConflict)
	assert.equal(fpConflict.reason, 'daemon')
	assert.match(conflictErrorMessage(fpConflict, 'tailcat'), /already connected via SSH/i)
})

test('Sidebar host picker is conditionally gated on multiple connected machines and PaneView/TerminalPane route per-workspace host', () => {
	const sidebarSrc = fs.readFileSync(
		path.join(import.meta.dirname, '../src/lib/components/Sidebar.svelte'),
		'utf8'
	)
	const paneViewSrc = fs.readFileSync(
		path.join(import.meta.dirname, '../src/lib/components/PaneView.svelte'),
		'utf8'
	)
	const termSrc = fs.readFileSync(
		path.join(import.meta.dirname, '../src/lib/components/TerminalPane.svelte'),
		'utf8'
	)

	assert.match(sidebarSrc, /showHostPicker\s*=\s*\$derived\(connectedHosts\.length\s*>\s*1\)/)
	assert.match(sidebarSrc, /\{#if showHostPicker\}[\s\S]*data-workspace-host-picker/)
	assert.match(paneViewSrc, /computerId=\{ownerWs\.computerId\}/)
	assert.match(termSrc, /lattice\.apiPrefixFor\(computerId\)/)
	assert.match(termSrc, /const remoteSeatId = pane\.seat \|\| pane\.id/)
})
