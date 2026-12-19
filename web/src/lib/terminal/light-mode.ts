/**
 * Light-mode TrueColor / 256-color ANSI SGR remapper for dark-themed TUIs
 * (Grok Build, OpenCode, Claude Code, Codex, AGY, etc.) running inside a light terminal.
 *
 * Many modern coding TUIs explicitly paint dark TrueColor backgrounds (`48;2;20;20;20`,
 * `48;2;36;36;36`) and light-gray foregrounds (`38;2;225;225;225`, `38;2;65;65;65`).
 * When Lattice switches to Light Mode, `remapAnsiForLightMode` preserves exact hues
 * while inverting dark backgrounds to crisp white/light-gray cards and adapting
 * foreground luminance for sharp readability — with zero CSS-filter blur and instant
 * toggling without restarting any running agent.
 */

const SGR_RE = /\x1b\[([0-9;]*)m/g;

function clampByte(n: number): number {
	return Math.max(0, Math.min(255, Math.round(n)));
}

function rgbToHsl(r: number, g: number, b: number): [number, number, number] {
	const rn = r / 255;
	const gn = g / 255;
	const bn = b / 255;
	const max = Math.max(rn, gn, bn);
	const min = Math.min(rn, gn, bn);
	const l = (max + min) / 2;
	if (max === min) return [0, 0, l];
	const d = max - min;
	const s = l > 0.5 ? d / (2 - max - min) : d / (max + min);
	let h = 0;
	if (max === rn) h = (gn - bn) / d + (gn < bn ? 6 : 0);
	else if (max === gn) h = (bn - rn) / d + 2;
	else h = (rn - gn) / d + 4;
	return [h / 6, s, l];
}

function hslToRgb(h: number, s: number, l: number): [number, number, number] {
	if (s === 0) {
		const v = clampByte(l * 255);
		return [v, v, v];
	}
	const hue2rgb = (p: number, q: number, t: number) => {
		let tt = t;
		if (tt < 0) tt += 1;
		if (tt > 1) tt -= 1;
		if (tt < 1 / 6) return p + (q - p) * 6 * tt;
		if (tt < 1 / 2) return q;
		if (tt < 2 / 3) return p + (q - p) * (2 / 3 - tt) * 6;
		return p;
	};
	const q = l < 0.5 ? l * (1 + s) : l + s - l * s;
	const p = 2 * l - q;
	return [
		clampByte(hue2rgb(p, q, h + 1 / 3) * 255),
		clampByte(hue2rgb(p, q, h) * 255),
		clampByte(hue2rgb(p, q, h - 1 / 3) * 255)
	];
}

/** Map an xterm 256-color index (16..255) to RGB. */
function xterm256ToRgb(idx: number): [number, number, number] | null {
	if (idx < 16 || idx > 255) return null;
	if (idx >= 232) {
		const v = 8 + (idx - 232) * 10;
		return [v, v, v];
	}
	const n = idx - 16;
	const r = Math.floor(n / 36);
	const g = Math.floor((n % 36) / 6);
	const b = n % 6;
	const steps = [0, 95, 135, 175, 215, 255];
	return [steps[r], steps[g], steps[b]];
}

export function remapBgRgbForLight(r: number, g: number, b: number): [number, number, number] {
	const [h, s, l] = rgbToHsl(r, g, b);
	// Already a light background -> keep as-is
	if (l >= 0.55) return [r, g, b];
	if (s < 0.16) {
		// Neutral dark canvas / elevated cards:
		// rgb(12..20) -> pure white #ffffff; rgb(36) -> #f2f2f2 subtle card; rgb(56) -> #e5e5e5
		const mappedL = l <= 0.085 ? 1 : Math.max(0.82, 1 - (l - 0.08) * 0.85);
		const v = clampByte(mappedL * 255);
		return [v, v, v];
	}
	// Tinted dark background (e.g. diff green/red, selection/highlight pill) -> soft light tint
	const mappedL = Math.max(0.85, Math.min(0.95, 0.96 - l * 0.25));
	const mappedS = Math.min(s, 0.52);
	return hslToRgb(h, mappedS, mappedL);
}

export function remapFgRgbForLight(r: number, g: number, b: number): [number, number, number] {
	const [h, s, l] = rgbToHsl(r, g, b);
	if (s < 0.16) {
		// Neutral grayscale foreground:
		// Light text (rgb 200..255) -> dark ink (rgb 16..55)
		// Mid muted (rgb 105..145) -> readable muted gray (rgb 95..118)
		// Dark borders/rules on dark bg (rgb 45..88) -> subtle light borders (rgb 165..205)
		const mappedL =
			l >= 0.58
				? Math.max(0.06, 1 - l)
				: l >= 0.36
					? 0.42
					: Math.min(0.8, 1 - l * 0.92);
		const v = clampByte(mappedL * 255);
		return [v, v, v];
	}
	// Chromatic foreground (green diffs, cyan paths, amber warnings, blue links):
	// Preserve hue and ensure crisp contrast on white (lightness <= 0.38).
	if (l <= 0.42) return [r, g, b];
	const mappedL = Math.max(0.28, Math.min(0.4, 0.72 - l * 0.48));
	const mappedS = Math.min(0.85, Math.max(s, 0.45));
	return hslToRgb(h, mappedS, mappedL);
}

const fgRemapCache = new Map<number, [number, number, number]>();
const bgRemapCache = new Map<number, [number, number, number]>();
const MAX_REMAP_CACHE = 2048;

function remapRgbCached(
	r: number,
	g: number,
	b: number,
	isBg: boolean
): [number, number, number] {
	const key = ((r & 0xff) << 16) | ((g & 0xff) << 8) | (b & 0xff);
	const cache = isBg ? bgRemapCache : fgRemapCache;
	const hit = cache.get(key);
	if (hit) return hit;
	const out = isBg ? remapBgRgbForLight(r, g, b) : remapFgRgbForLight(r, g, b);
	if (cache.size >= MAX_REMAP_CACHE) cache.clear();
	cache.set(key, out);
	return out;
}

/**
 * Remap explicit dark-theme SGR escape sequences in a raw PTY chunk for Light Mode.
 * Fast path: returns `chunk` untouched when no `\x1b[` escape is present.
 */
export function remapAnsiForLightMode(chunk: string): string {
	if (!chunk || !chunk.includes('\x1b[')) return chunk;
	SGR_RE.lastIndex = 0;
	return chunk.replace(SGR_RE, (full, body: string) => {
		if (!body) return full;
		const raw = body.split(';');
		let changed = false;
		const out: string[] = [];

		for (let i = 0; i < raw.length; i++) {
			const code = Number(raw[i] === '' ? 0 : raw[i]);

			// Standard ANSI black background (40) -> default light background (49)
			if (code === 40) {
				out.push('49');
				changed = true;
				continue;
			}

			// TrueColor foreground (38;2;r;g;b) or background (48;2;r;g;b)
			if ((code === 38 || code === 48) && raw[i + 1] === '2' && i + 4 < raw.length) {
				const r = Number(raw[i + 2]);
				const g = Number(raw[i + 3]);
				const b = Number(raw[i + 4]);
				if (Number.isFinite(r) && Number.isFinite(g) && Number.isFinite(b)) {
					const [nr, ng, nb] = remapRgbCached(r, g, b, code === 48);
					out.push(String(code), '2', String(nr), String(ng), String(nb));
					if (nr !== r || ng !== g || nb !== b) changed = true;
					i += 4;
					continue;
				}
			}

			// 256-color foreground (38;5;n) or background (48;5;n)
			if ((code === 38 || code === 48) && raw[i + 1] === '5' && i + 2 < raw.length) {
				const idx = Number(raw[i + 2]);
				const rgb = Number.isFinite(idx) ? xterm256ToRgb(idx) : null;
				if (rgb) {
					const [nr, ng, nb] = remapRgbCached(rgb[0], rgb[1], rgb[2], code === 48);
					out.push(String(code), '2', String(nr), String(ng), String(nb));
					if (nr !== rgb[0] || ng !== rgb[1] || nb !== rgb[2]) changed = true;
					i += 2;
					continue;
				}
			}

			out.push(raw[i]);
		}

		return changed ? `\x1b[${out.join(';')}m` : full;
	});
}
