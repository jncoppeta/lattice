import test from 'node:test'
import assert from 'node:assert/strict'
import {
	applyHeldDraftInput,
	computeImeDiff,
	MobileImeDiffEngine
} from '../src/lib/terminal/android-ime.ts'

function applyToTerminalLine(line, seq) {
	const chars = Array.from(line)
	for (const ch of Array.from(seq)) {
		if (ch === '\x7f') chars.pop()
		else chars.push(ch)
	}
	return chars.join('')
}

test('applyHeldDraftInput handles Backspace cleanly and strips control bytes (no missing-glyph boxes)', () => {
	let draft = ''
	draft = applyHeldDraftInput(draft, 'yo')
	assert.equal(draft, 'yo')
	// 11 Backspaces (0x7f) must erase "yo" cleanly instead of appending ▯▯▯▯▯▯▯▯▯▯▯
	draft = applyHeldDraftInput(draft, '\x7f'.repeat(11))
	assert.equal(draft, '')
	draft = applyHeldDraftInput(draft, 'hello')
	draft = applyHeldDraftInput(draft, '\x7f\x7f')
	assert.equal(draft, 'hel')
	// Control characters & escape sequences are ignored cleanly
	draft = applyHeldDraftInput(draft, '\x03\x1b[A\x00')
	assert.equal(draft, 'hel')
	draft = applyHeldDraftInput(draft, 'lo\r\nworld')
	assert.equal(draft, 'hello world')
})

test('computeImeDiff computes minimal code-point diffs without resending already-typed text', () => {
	assert.equal(computeImeDiff('hello ', 'hello. '), '\x7f. ')
	assert.equal(computeImeDiff('teh', 'the'), '\x7f\x7fhe')
	assert.equal(computeImeDiff('hello', 'hello world'), ' world')
	assert.equal(computeImeDiff('hello', 'hello'), '')
	assert.equal(computeImeDiff('hi 😀', 'hi 🚀'), '\x7f🚀')
})

test('MobileImeDiffEngine reproduces Samsung Keyboard multi-word + re-composition + autocorrect with ZERO duplication', () => {
	const eng = new MobileImeDiffEngine()
	let ptyLine = ''
	const feed = (val, type = 'insertCompositionText') => {
		const diff = eng.syncValue(val, type)
		ptyLine = applyToTerminalLine(ptyLine, diff)
		return diff
	}

	// Word 1: "hello" typed letter by letter while Samsung Keyboard composes
	eng.onCompositionStart('')
	feed('h')
	feed('he')
	feed('hel')
	feed('hell')
	feed('hello')
	// Space commits "hello "
	feed('hello ', 'insertText')
	ptyLine = applyToTerminalLine(ptyLine, eng.onCompositionEnd('hello '))
	assert.equal(ptyLine, 'hello ')

	// Word 2: Samsung Keyboard re-opens composition over existing buffer and types "world"
	eng.onCompositionStart('hello ')
	feed('hello w')
	feed('hello wo')
	feed('hello wor')
	feed('hello worl')
	feed('hello world')
	// Gboard/Samsung autocorrect turns "world" into "worlds"
	feed('hello worlds', 'insertCompositionText')
	ptyLine = applyToTerminalLine(ptyLine, eng.onCompositionEnd('hello worlds'))
	assert.equal(ptyLine, 'hello worlds')

	// Double-space turns trailing space into ". "
	feed('hello worlds ', 'insertText')
	feed('hello worlds. ', 'insertText')
	assert.equal(ptyLine, 'hello worlds. ')

	// Backspace deletes two chars cleanly
	feed('hello worlds.', 'deleteContentBackward')
	feed('hello worlds', 'deleteContentBackward')
	assert.equal(ptyLine, 'hello worlds')

	// Enter submits cleanly and resets buffer
	const enterOut = eng.syncValue('hello worlds\n', 'insertLineBreak')
	assert.equal(enterOut, '\r')
	assert.equal(eng.committed, '')

	// Enter with uncommitted trailing text flushes the diff + CR atomically
	eng.onCompositionStart('')
	feed('ech')
	const enterWithTail = eng.syncValue('echo\n', 'insertLineBreak')
	assert.equal(enterWithTail, 'o\r')
	assert.equal(eng.committed, '')
})
