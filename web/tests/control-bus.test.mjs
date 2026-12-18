import test from 'node:test'
import assert from 'node:assert/strict'
import { encodeKeyName } from '../control-bus.mjs'

test('encodeKeyName maps named keys, arrows, Shift+Enter, Ctrl+C, and Alt chords', () => {
	assert.equal(encodeKeyName('Enter').toString('utf8'), '\r')
	assert.equal(encodeKeyName('Shift+Enter').toString('utf8'), '\x1b\r')
	assert.equal(encodeKeyName('Shift+Tab').toString('utf8'), '\x1b[Z')
	assert.equal(encodeKeyName('Esc').toString('utf8'), '\x1b')
	assert.equal(encodeKeyName('Up').toString('utf8'), '\x1b[A')
	assert.equal(encodeKeyName('Ctrl+C')[0], 0x03)
	assert.equal(encodeKeyName('Ctrl+D')[0], 0x04)
	assert.equal(encodeKeyName('Alt+x').toString('utf8'), '\x1bx')
})
