import test from 'node:test'
import assert from 'node:assert/strict'
import { selectGeometryWinner } from '../pty-raw.mjs'

function makeClient(overrides = {}) {
	return {
		closed: false,
		observe: false,
		wantCols: 120,
		wantRows: 40,
		activityStamp: 0,
		joinedAt: 1000,
		...overrides
	}
}

test('selectGeometryWinner: solo viewer immediately owns geometry', () => {
	const c1 = makeClient({ wantCols: 134, wantRows: 65, joinedAt: 1000 })
	const res = selectGeometryWinner([c1], null)
	assert.equal(res.winner, c1)
	assert.equal(res.visibleCount, 1)
})

test('selectGeometryWinner: passive mobile/desktop joiners never steal geometry from incumbent viewer', () => {
	const incumbent = makeClient({ wantCols: 134, wantRows: 65, activityStamp: 0, joinedAt: 1000 })
	const mobileJoiner = makeClient({ wantCols: 52, wantRows: 46, activityStamp: 0, joinedAt: 2000 })
	const desktopJoiner = makeClient({ wantCols: 89, wantRows: 62, activityStamp: 0, joinedAt: 3000 })

	// Incumbent is currentWinner -> stays sticky even as newer passive viewers join
	const res = selectGeometryWinner([incumbent, mobileJoiner, desktopJoiner], incumbent)
	assert.equal(res.winner, incumbent)
	assert.equal(res.visibleCount, 3)

	// Even when activeWinner was reset, tie-breaker picks longest-present viewer (earliest joinedAt), never newest visitor
	const resNoCurrent = selectGeometryWinner([mobileJoiner, desktopJoiner, incumbent], null)
	assert.equal(resNoCurrent.winner, incumbent)
	assert.equal(resNoCurrent.visibleCount, 3)
})

test('selectGeometryWinner: explicit interaction (higher activityStamp) cleanly claims geometry', () => {
	const incumbent = makeClient({ wantCols: 134, wantRows: 65, activityStamp: 0, joinedAt: 1000 })
	const activeTyper = makeClient({ wantCols: 89, wantRows: 62, activityStamp: 5, joinedAt: 2000 })

	const res = selectGeometryWinner([incumbent, activeTyper], incumbent)
	assert.equal(res.winner, activeTyper)
	assert.equal(res.visibleCount, 2)

	// Once incumbent types back (activityStamp 6 > 5), ownership transfers cleanly back
	incumbent.activityStamp = 6
	const resBack = selectGeometryWinner([incumbent, activeTyper], activeTyper)
	assert.equal(resBack.winner, incumbent)
})

test('selectGeometryWinner: when activeWinner hides (observe:true) or closes, ownership restores to incumbent', () => {
	const user1 = makeClient({ wantCols: 134, wantRows: 65, activityStamp: 1, joinedAt: 1000 })
	const user2 = makeClient({ wantCols: 52, wantRows: 46, activityStamp: 2, joinedAt: 2000, observe: true })
	const user3 = makeClient({ wantCols: 100, wantRows: 35, activityStamp: 0, joinedAt: 3000 })

	const res = selectGeometryWinner([user1, user2, user3], user2)
	assert.equal(res.winner, user1)
	assert.equal(res.visibleCount, 2)

	// If all visible viewers leave, winner becomes null
	user1.closed = true
	user3.observe = true
	const resEmpty = selectGeometryWinner([user1, user2, user3], user1)
	assert.equal(resEmpty.winner, null)
	assert.equal(resEmpty.visibleCount, 0)
})
