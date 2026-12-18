import test from 'node:test'
import assert from 'node:assert/strict'
import {
	applyModifiersToData,
	emptyLatch,
	encodeCtrlChar,
	encodeKeyEventUnderModifiers,
	encodeSpecialKey,
	latchState,
	releaseLatched,
	stepModifier
} from '../src/lib/terminal/keys.ts'

test('stepModifier cycles off -> once -> locked -> off and releaseLatched keeps locked', () => {
	let latch = emptyLatch()
	assert.equal(latchState(latch, 'shift'), 'off')

	latch = stepModifier(latch, 'shift')
	assert.equal(latchState(latch, 'shift'), 'once')
	assert.equal(latch.held.shift, true)
	assert.equal(latch.locked.shift, false)

	// Releasing a once-armed modifier drops it back to off
	const afterOnce = releaseLatched(latch)
	assert.equal(latchState(afterOnce, 'shift'), 'off')

	// Stepping again locks Shift
	latch = stepModifier(latch, 'shift')
	assert.equal(latchState(latch, 'shift'), 'locked')
	assert.equal(latch.held.shift, true)
	assert.equal(latch.locked.shift, true)

	// Releasing keeps locked Shift active
	const afterLocked = releaseLatched(latch)
	assert.equal(latchState(afterLocked, 'shift'), 'locked')

	// Third tap turns Shift off
	latch = stepModifier(latch, 'shift')
	assert.equal(latchState(latch, 'shift'), 'off')
})

test('encodeSpecialKey handles Shift+Tab, Shift+Enter, Backspace, arrows with modifiers, and Ctrl+C', () => {
	assert.equal(encodeSpecialKey('Escape', { ctrl: false, alt: false, shift: false }), '\x1b')
	assert.equal(encodeSpecialKey('Tab', { ctrl: false, alt: false, shift: true }), '\x1b[Z')
	assert.equal(encodeSpecialKey('Tab', { ctrl: false, alt: true, shift: false }), '\x1b\t')
	assert.equal(encodeSpecialKey('Enter', { ctrl: false, alt: false, shift: true }), '\x1b\r')
	assert.equal(encodeSpecialKey('Enter', { ctrl: false, alt: true, shift: false }), '\x1b\r')
	assert.equal(encodeSpecialKey('Enter', { ctrl: false, alt: false, shift: false }), '\r')
	assert.equal(encodeSpecialKey('Backspace', { ctrl: false, alt: true, shift: false }), '\x1b\x7f')
	assert.equal(encodeSpecialKey('Backspace', { ctrl: true, alt: false, shift: false }), '\x08')
	assert.equal(encodeSpecialKey('ArrowUp', { ctrl: false, alt: false, shift: false }), '\x1b[A')
	assert.equal(encodeSpecialKey('ArrowRight', { ctrl: true, alt: false, shift: false }), '\x1b[1;5C')
	assert.equal(encodeSpecialKey('ArrowLeft', { ctrl: true, alt: false, shift: true }), '\x1b[1;6D')
	assert.equal(encodeSpecialKey('CtrlC', { ctrl: false, alt: false, shift: false }), '\x03')
})

test('encodeCtrlChar maps letters, punctuation, digits, and Alt+Ctrl chords', () => {
	assert.equal(encodeCtrlChar('c'), '\x03')
	assert.equal(encodeCtrlChar('C'), '\x03')
	assert.equal(encodeCtrlChar('d'), '\x04')
	assert.equal(encodeCtrlChar('l'), '\x0c')
	assert.equal(encodeCtrlChar('z'), '\x1a')
	assert.equal(encodeCtrlChar('['), '\x1b')
	assert.equal(encodeCtrlChar(' '), '\x00')
	assert.equal(encodeCtrlChar('/'), '\x1f')
	assert.equal(encodeCtrlChar('?'), '\x7f')
	assert.equal(encodeCtrlChar('c', true), '\x1b\x03')
})

test('applyModifiersToData transforms single keys, ANSI arrows, and multi-char IME commits', () => {
	assert.deepEqual(
		applyModifiersToData('a', { ctrl: false, alt: false, shift: true }),
		{ out: 'A', consumed: true }
	)
	assert.deepEqual(
		applyModifiersToData('1', { ctrl: false, alt: false, shift: true }),
		{ out: '!', consumed: true }
	)
	assert.deepEqual(
		applyModifiersToData('c', { ctrl: true, alt: false, shift: false }),
		{ out: '\x03', consumed: true }
	)
	assert.deepEqual(
		applyModifiersToData('b', { ctrl: false, alt: true, shift: false }),
		{ out: '\x1bb', consumed: true }
	)
	assert.deepEqual(
		applyModifiersToData('b', { ctrl: false, alt: true, shift: true }),
		{ out: '\x1bB', consumed: true }
	)
	assert.deepEqual(
		applyModifiersToData('\r', { ctrl: false, alt: false, shift: true }),
		{ out: '\x1b\r', consumed: true }
	)
	assert.deepEqual(
		applyModifiersToData('\x1b[A', { ctrl: true, alt: false, shift: false }),
		{ out: '\x1b[1;5A', consumed: true }
	)

	// Multi-char mobile IME commit: Shift locked shifts ALL characters
	assert.deepEqual(
		applyModifiersToData(
			'hello 123',
			{ ctrl: false, alt: false, shift: true },
			{ ctrl: false, alt: false, shift: true }
		),
		{ out: 'HELLO !@#', consumed: true }
	)

	// Multi-char mobile IME commit: Shift armed once shifts first character only
	assert.deepEqual(
		applyModifiersToData(
			'hello',
			{ ctrl: false, alt: false, shift: true },
			{ ctrl: false, alt: false, shift: false }
		),
		{ out: 'Hello', consumed: true }
	)

	// Unrelated escape sequences (e.g. mouse SGR) are never mangled
	assert.deepEqual(
		applyModifiersToData('\x1b[<0;10;5M', { ctrl: true, alt: false, shift: false }),
		{ out: '\x1b[<0;10;5M', consumed: false }
	)
})

test('encodeKeyEventUnderModifiers encodes keydown events under latched mobile modifiers', () => {
	// Ctrl latched + pressing 'c' produces Ctrl+C (\x03)
	assert.deepEqual(
		encodeKeyEventUnderModifiers({ key: 'c' }, { ctrl: true, alt: false, shift: false }),
		{ out: '\x03', consumed: true }
	)
	// Shift latched + pressing 'a' produces 'A'
	assert.deepEqual(
		encodeKeyEventUnderModifiers({ key: 'a' }, { ctrl: false, alt: false, shift: true }),
		{ out: 'A', consumed: true }
	)
	// Shift latched + Tab produces Backtab
	assert.deepEqual(
		encodeKeyEventUnderModifiers({ key: 'Tab' }, { ctrl: false, alt: false, shift: true }),
		{ out: '\x1b[Z', consumed: true }
	)
	// Shift latched + Enter produces newline escape
	assert.deepEqual(
		encodeKeyEventUnderModifiers({ key: 'Enter' }, { ctrl: false, alt: false, shift: true }),
		{ out: '\x1b\r', consumed: true }
	)
	// Ctrl latched + ArrowUp produces xterm modified arrow
	assert.deepEqual(
		encodeKeyEventUnderModifiers({ key: 'ArrowUp' }, { ctrl: true, alt: false, shift: false }),
		{ out: '\x1b[1;5A', consumed: true }
	)
	// Modifier-only keys, IME Unidentified, and Meta shortcuts pass through (null)
	assert.equal(
		encodeKeyEventUnderModifiers({ key: 'Shift' }, { ctrl: true, alt: false, shift: false }),
		null
	)
	assert.equal(
		encodeKeyEventUnderModifiers({ key: 'Unidentified' }, { ctrl: true, alt: false, shift: false }),
		null
	)
	assert.equal(
		encodeKeyEventUnderModifiers(
			{ key: 'c', metaKey: true },
			{ ctrl: false, alt: false, shift: true }
		),
		null
	)
})

test('encodeSgrMouseClick encodes 0-based cells as 1-based SGR 1006 press+release sequences', async () => {
	const { encodeSgrMouseClick } = await import('../src/lib/terminal/keys.ts')
	assert.equal(encodeSgrMouseClick(0, 0, 0), '\x1b[<0;1;1M\x1b[<0;1;1m')
	assert.equal(encodeSgrMouseClick(9, 4, 0), '\x1b[<0;10;5M\x1b[<0;10;5m')
	assert.equal(encodeSgrMouseClick(5, 2, 1), '\x1b[<1;6;3M\x1b[<1;6;3m')
	assert.equal(
		encodeSgrMouseClick(3, 1, 0, { ctrlKey: true, shiftKey: true }),
		'\x1b[<20;4;2M\x1b[<20;4;2m'
	)
})
