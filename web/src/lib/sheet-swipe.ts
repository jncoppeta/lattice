/**
 * Ovis-parity touch swipe-down-to-dismiss controller for mobile bottom sheets.
 *
 * Mirrors Ovis `apps/web/src/lib/sheets.ts`:
 *   - Only engages on narrow viewports (<=640px) with a single touch when every
 *     scrollable ancestor inside the sheet is at `scrollTop === 0`.
 *   - Ignores gestures originating in form controls or horizontally scrollable strips.
 *   - Moves the sheet 1:1 with the finger, fades the backdrop scrim proportionally,
 *     and dismisses if dragged > 30% of sheet height or flicked faster than 0.5 px/ms;
 *     otherwise springs cleanly back into place.
 */

const SLOP_PX = 8;
export const SHEET_DISMISS_SHARE = 0.3;
export const SHEET_FLICK_SPEED = 0.5;
const REST_MS = 100;

export type SheetDragVerdict = 'pending' | 'drag' | 'ignore';

export function evaluateSheetDragVerdict(
	dx: number,
	dy: number,
	scrolled: number
): SheetDragVerdict {
	if (Math.abs(dx) < SLOP_PX && Math.abs(dy) < SLOP_PX) return 'pending';
	if (dy <= 0 || Math.abs(dx) >= Math.abs(dy) || scrolled > 0) return 'ignore';
	return 'drag';
}

export function shouldDismissSheet(offset: number, height: number, speed: number): boolean {
	return offset > height * SHEET_DISMISS_SHARE || (speed > SHEET_FLICK_SPEED && offset > SLOP_PX);
}

function scrolledUnder(target: EventTarget | null, surface: HTMLElement): number {
	for (let node = target instanceof Element ? target : null; node; node = node.parentElement) {
		if (node.scrollTop > 0) return node.scrollTop;
		if (node === surface) break;
	}
	return 0;
}

function ownsTouchGesture(target: EventTarget | null, surface: HTMLElement): boolean {
	for (let node = target instanceof Element ? target : null; node && node !== surface; node = node.parentElement) {
		if (node.getAttribute('data-sheet-no-drag') !== null) return true;
		if (
			node instanceof HTMLElement &&
			(node.isContentEditable || /^(?:INPUT|TEXTAREA|SELECT)$/.test(node.tagName))
		) {
			return true;
		}
		if (node instanceof HTMLElement && node.scrollWidth > node.clientWidth + 4) {
			const style = getComputedStyle(node);
			if (style.overflowX === 'auto' || style.overflowX === 'scroll') return true;
		}
	}
	return false;
}

export function attachSheetSwipe(
	surface: HTMLElement,
	opts: {
		backdrop?: HTMLElement | null;
		isEnabled: () => boolean;
		onDismiss: () => void;
	}
): () => void {
	let stroke: { x: number; y: number; scrolled: number } | null = null;
	let drag: { height: number; offset: number; at: number; speed: number } | null = null;

	const settle = () => {
		surface.style.transition = 'transform 220ms cubic-bezier(0.22, 1, 0.36, 1)';
		surface.style.transform = '';
		if (opts.backdrop) {
			opts.backdrop.style.transition = 'opacity 220ms ease-out';
			opts.backdrop.style.opacity = '';
		}
		const clear = () => {
			surface.style.transition = '';
			if (opts.backdrop) opts.backdrop.style.transition = '';
		};
		surface.addEventListener('transitionend', clear, { once: true });
	};

	const onTouchStart = (event: TouchEvent) => {
		if (drag) settle();
		stroke = null;
		drag = null;
		if (!opts.isEnabled() || event.touches.length !== 1) return;
		const touch = event.touches[0];
		if (!touch || !surface.contains(event.target as Node)) return;
		if (ownsTouchGesture(event.target, surface)) return;
		stroke = {
			x: touch.clientX,
			y: touch.clientY,
			scrolled: scrolledUnder(event.target, surface)
		};
	};

	const onTouchMove = (event: TouchEvent) => {
		if (!stroke || event.touches.length !== 1) return;
		const touch = event.touches[0];
		if (!touch) return;
		const dx = touch.clientX - stroke.x;
		const dy = touch.clientY - stroke.y;
		if (!drag) {
			const verdict = evaluateSheetDragVerdict(dx, dy, stroke.scrolled);
			if (verdict === 'pending') return;
			if (verdict === 'ignore') {
				stroke = null;
				return;
			}
			drag = {
				height: Math.max(1, surface.getBoundingClientRect().height),
				offset: 0,
				at: event.timeStamp,
				speed: 0
			};
			surface.style.transition = 'none';
			if (opts.backdrop) opts.backdrop.style.transition = 'none';
		}
		event.preventDefault();
		const offset = Math.max(0, dy);
		const elapsed = event.timeStamp - drag.at;
		if (elapsed > 0) {
			const inst = (offset - drag.offset) / elapsed;
			drag.speed = drag.speed * 0.65 + inst * 0.35;
		}
		drag.offset = offset;
		drag.at = event.timeStamp;
		surface.style.transform = `translate3d(0, ${offset}px, 0)`;
		if (opts.backdrop) {
			const ratio = Math.max(0.15, 1 - Math.min(1, offset / drag.height));
			opts.backdrop.style.opacity = String(ratio);
		}
	};

	const onTouchEnd = (event: TouchEvent) => {
		const was = drag;
		stroke = null;
		drag = null;
		if (!was) return;
		if (event.timeStamp - was.at > REST_MS) was.speed = 0;
		if (event.type === 'touchend' && shouldDismissSheet(was.offset, was.height, was.speed)) {
			surface.style.transition = 'transform 180ms ease-in';
			surface.style.transform = `translate3d(0, ${was.height}px, 0)`;
			if (opts.backdrop) {
				opts.backdrop.style.transition = 'opacity 180ms ease-in';
				opts.backdrop.style.opacity = '0';
			}
			setTimeout(() => {
				surface.style.transition = '';
				surface.style.transform = '';
				if (opts.backdrop) {
					opts.backdrop.style.transition = '';
					opts.backdrop.style.opacity = '';
				}
				opts.onDismiss();
			}, 160);
			return;
		}
		settle();
	};

	surface.addEventListener('touchstart', onTouchStart, { passive: true });
	surface.addEventListener('touchmove', onTouchMove, { passive: false });
	surface.addEventListener('touchend', onTouchEnd, { passive: true });
	surface.addEventListener('touchcancel', onTouchEnd, { passive: true });
	return () => {
		surface.removeEventListener('touchstart', onTouchStart);
		surface.removeEventListener('touchmove', onTouchMove);
		surface.removeEventListener('touchend', onTouchEnd);
		surface.removeEventListener('touchcancel', onTouchEnd);
	};
}
