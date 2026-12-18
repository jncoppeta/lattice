/**
 * Host OS sleep / wake detector (modeled on Ovis `relay-wake.ts`).
 *
 * Compares wall clock (`Date.now()`) against monotonic clock (`performance.now()`)
 * on a 5-second interval. If wall time jumps forward faster than monotonic time
 * (or the interval oversleeps by > 15s), the host resumed from suspend/sleep and
 * half-open SSH / OpenTunnel sockets should be probed and redialed immediately.
 * Immune to backwards NTP adjustments.
 */

export function createWakeDetector({
	onWake,
	intervalMs = 5_000,
	wallJumpMs = 10_000,
	oversleepMs = 15_000,
	nowWall = () => Date.now(),
	nowMono = () => performance.now()
} = {}) {
	let lastWall = nowWall()
	let lastMono = nowMono()
	let timer = null

	function check() {
		const curWall = nowWall()
		const curMono = nowMono()
		const wallDelta = curWall - lastWall
		const monoDelta = curMono - lastMono
		lastWall = curWall
		lastMono = curMono

		// Ignore negative NTP clock steps; detect forward sleep jumps or timer oversleeps
		const wallAhead = wallDelta - monoDelta
		if (wallAhead > wallJumpMs || monoDelta > intervalMs + oversleepMs) {
			try {
				onWake?.({ wallDelta, monoDelta, wallAhead })
			} catch {
				/* ignore callback error */
			}
			return true
		}
		return false
	}

	function start() {
		if (timer) return
		lastWall = nowWall()
		lastMono = nowMono()
		timer = setInterval(check, intervalMs)
		timer.unref?.()
	}

	function stop() {
		if (timer) {
			clearInterval(timer)
			timer = null
		}
	}

	return { start, stop, check }
}
