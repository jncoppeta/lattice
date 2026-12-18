import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
	LATTICE_GLOBAL_INSTRUCTIONS,
	LATTICE_INSTRUCTIONS_END,
	LATTICE_INSTRUCTIONS_START,
	syncHarnessIntegrations,
	upsertManagedBlock
} from '../harness-integration.mjs'

test('upsertManagedBlock preserves user content and updates idempotently', () => {
	const userDoc = '# My Custom Rules\n\nAlways write tests.\n'
	const first = upsertManagedBlock(userDoc)
	assert.ok(first.startsWith('# My Custom Rules\n\nAlways write tests.\n\n'))
	assert.ok(first.includes(LATTICE_INSTRUCTIONS_START))
	assert.ok(first.includes(LATTICE_INSTRUCTIONS_END))
	assert.ok(first.includes('lattice dag set'))

	// Second pass with same block produces identical output (no duplication)
	const second = upsertManagedBlock(first)
	assert.equal(second, first)

	// Updating block replaces only between markers and keeps trailing user content
	const withTrailing = `${first}\n## Extra User Note\nKeep me.\n`
	const updated = upsertManagedBlock(withTrailing, `${LATTICE_INSTRUCTIONS_START}\nUPDATED\n${LATTICE_INSTRUCTIONS_END}`)
	assert.ok(updated.includes('Always write tests.'))
	assert.ok(updated.includes('UPDATED'))
	assert.ok(updated.includes('## Extra User Note\nKeep me.'))
	assert.equal(updated.split(LATTICE_INSTRUCTIONS_START).length - 1, 1)
})

test('syncHarnessIntegrations installs skill symlinks and global instruction blocks across installed harnesses', () => {
	const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-harness-sync-'))
	try {
		// Create installed harness roots
		fs.mkdirSync(path.join(tmp, '.config', 'opencode'), { recursive: true })
		fs.mkdirSync(path.join(tmp, '.claude'), { recursive: true })
		fs.mkdirSync(path.join(tmp, '.codex'), { recursive: true })
		fs.mkdirSync(path.join(tmp, '.grok'), { recursive: true })
		fs.mkdirSync(path.join(tmp, '.gemini', 'config'), { recursive: true })

		// Pre-existing user content in ~/.claude/CLAUDE.md
		fs.writeFileSync(path.join(tmp, '.claude', 'CLAUDE.md'), '# User Claude Rules\n', 'utf8')

		const res = syncHarnessIntegrations({ homeDir: tmp })
		assert.deepEqual(res.errors, [])
		assert.equal(res.skillUpdated, true)
		assert.equal(res.skillLinks.length, 5)
		assert.equal(res.instructionFiles.length, 5)

		// Verify OpenCode AGENTS.md and Claude CLAUDE.md
		const ocAgents = fs.readFileSync(path.join(tmp, '.config', 'opencode', 'AGENTS.md'), 'utf8')
		assert.equal(ocAgents, `${LATTICE_GLOBAL_INSTRUCTIONS}\n`)
		const claudeMd = fs.readFileSync(path.join(tmp, '.claude', 'CLAUDE.md'), 'utf8')
		assert.ok(claudeMd.startsWith('# User Claude Rules\n'))
		assert.ok(claudeMd.includes('NEVER'))
		assert.ok(claudeMd.includes('lattice dag set'))

		// Verify skill file copied and symlinked
		const opencodeSkill = fs.readFileSync(path.join(tmp, '.config', 'opencode', 'skills', 'lattice', 'SKILL.md'), 'utf8')
		assert.ok(opencodeSkill.includes('REQUIRED whenever the user asks'))
	} finally {
		fs.rmSync(tmp, { recursive: true, force: true })
	}
})
