import test from 'node:test'
import assert from 'node:assert/strict'
import { DEC_2026_BSU, DEC_2026_ESU, SyncOutputCoalescer, isTerminalAutoResponse } from '../src/lib/terminal/sync-output.ts'

test('isTerminalAutoResponse identifies xterm CPR, DA1/DA2, DSR, DECRPM, and OSC 10/11 replies without blocking user keys', () => {
	assert.equal(isTerminalAutoResponse('\x1b[16;3R'), true)
	assert.equal(isTerminalAutoResponse('\x1b[?1;2c'), true)
	assert.equal(isTerminalAutoResponse('\x1b[>0;276;0c'), true)
	assert.equal(isTerminalAutoResponse('\x1b[?2026;2$y'), true)
	assert.equal(isTerminalAutoResponse('\x1b]11;rgb:0c0c/0c0c/0c0c\x07'), true)
	assert.equal(isTerminalAutoResponse('\x1b[16;3R\x1b[19;3R'), true)
	// Must NEVER block normal user input, arrows, Esc, Shift+Enter, or mouse SGR clicks!
	assert.equal(isTerminalAutoResponse('a'), false)
	assert.equal(isTerminalAutoResponse('\x1b'), false)
	assert.equal(isTerminalAutoResponse('\x1b[A'), false)
	assert.equal(isTerminalAutoResponse('\x1b\r'), false)
	assert.equal(isTerminalAutoResponse('\x1b[<0;12;8M'), false)
	assert.equal(isTerminalAutoResponse('\x1b[200~hello\x1b[201~'), false)
})

test('SyncOutputCoalescer holds split DEC 2026 chunks until ESU completes the atomic frame', () => {
	const flushed = []
	let frameCb = null
	const coalescer = new SyncOutputCoalescer({
		onFlush: (d) => flushed.push(d),
		maxSyncHoldMs: 100,
		scheduleFrame: (cb) => {
			frameCb = cb
			return () => {
				frameCb = null
			}
		}
	})

	// Simulate Codex splitting a single redraw across 3 chunks
	coalescer.push(`${DEC_2026_BSU}\x1b[?25l`)
	assert.equal(flushed.length, 0)
	assert.equal(frameCb, null, 'must not schedule frame flush mid-DEC-2026 block')

	coalescer.push('\x1b[1;1HHello world')
	assert.equal(flushed.length, 0)
	assert.equal(frameCb, null)

	coalescer.push(`\x1b[?25h${DEC_2026_ESU}`)
	assert.ok(frameCb, 'schedules atomic frame flush once ESU arrives')
	frameCb()
	assert.equal(flushed.length, 1)
	assert.equal(flushed[0], `${DEC_2026_BSU}\x1b[?25l\x1b[1;1HHello world\x1b[?25h${DEC_2026_ESU}`)
	coalescer.dispose()
})

test('SyncOutputCoalescer handles BSU/ESU escape sequence split across chunk boundary', () => {
	const flushed = []
	let frameCb = null
	const coalescer = new SyncOutputCoalescer({
		onFlush: (d) => flushed.push(d),
		scheduleFrame: (cb) => {
			frameCb = cb
			return () => {
				frameCb = null
			}
		}
	})

	coalescer.push('\x1b[?20')
	coalescer.push('26hBODY')
	assert.equal(flushed.length, 0)
	// Even if an earlier frame callback fires while inSyncUpdate, it must NOT flush half-frame!
	if (frameCb) frameCb()
	assert.equal(flushed.length, 0)

	coalescer.push('\x1b[?20')
	coalescer.push('26l')
	assert.ok(frameCb)
	frameCb()
	assert.equal(flushed.length, 1)
	assert.equal(flushed[0], '\x1b[?2026hBODY\x1b[?2026l')
	coalescer.dispose()
})

test('SyncOutputCoalescer flushes quiet plain-text keystroke echo in 0ms without delaying rAF', () => {
	const flushed = []
	let frameCb = null
	const coalescer = new SyncOutputCoalescer({
		onFlush: (d) => flushed.push(d),
		scheduleFrame: (cb) => {
			frameCb = cb
			return () => {
				frameCb = null
			}
		}
	})

	// Plain keystroke echo after idle flushes immediately (0ms)
	coalescer.push('a')
	assert.equal(flushed.length, 1)
	assert.equal(flushed[0], 'a')
	assert.equal(frameCb, null)

	// Immediate follow-up burst within 20ms coalesces into a single rAF flush
	coalescer.push('b')
	coalescer.push('c')
	assert.equal(flushed.length, 1)
	assert.ok(frameCb)
	frameCb()
	assert.equal(flushed.length, 2)
	assert.equal(flushed[1], 'bc')
	coalescer.dispose()
})
