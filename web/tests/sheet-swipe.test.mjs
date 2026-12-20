import assert from 'node:assert/strict'
import test from 'node:test'

import { evaluateSheetDragVerdict, shouldDismissSheet } from '../src/lib/sheet-swipe.ts'

test('evaluateSheetDragVerdict distinguishes vertical pull-down from horizontal swipes and scrolled content', () => {
	assert.equal(evaluateSheetDragVerdict(3, 4, 0), 'pending')
	assert.equal(evaluateSheetDragVerdict(2, 16, 0), 'drag')
	assert.equal(evaluateSheetDragVerdict(2, -16, 0), 'ignore')
	assert.equal(evaluateSheetDragVerdict(18, 12, 0), 'ignore')
	assert.equal(evaluateSheetDragVerdict(0, 20, 42), 'ignore')
})

test('shouldDismissSheet follows Ovis 30% distance and 0.5 px/ms flick thresholds', () => {
	assert.equal(shouldDismissSheet(100, 700, 0.1), false)
	assert.equal(shouldDismissSheet(220, 700, 0.1), true)
	assert.equal(shouldDismissSheet(20, 700, 0.7), true)
	assert.equal(shouldDismissSheet(4, 700, 0.9), false)
})
