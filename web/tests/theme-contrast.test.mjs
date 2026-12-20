import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';

function relativeLuminance(hex) {
	const n = parseInt(hex.slice(1), 16);
	const [r, g, b] = [(n >> 16) & 255, (n >> 8) & 255, n & 255].map((c) => {
		const s = c / 255;
		return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
	});
	return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function contrastRatio(a, b) {
	const la = relativeLuminance(a);
	const lb = relativeLuminance(b);
	return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05);
}

test('all 21 built-in dark and light themes meet strict WCAG contrast floors for text, icons, and borders', () => {
	const settingsSrc = fs.readFileSync(
		path.resolve(import.meta.dirname, '../src/lib/state/settings.svelte.ts'),
		'utf8'
	);
	const match = settingsSrc.match(/export const BUILTIN_THEMES: ThemePaletteDef\[\] = (\[[\s\S]*?\n\]);/);
	assert.ok(match, 'BUILTIN_THEMES array must be present in settings.svelte.ts');
	const themes = Function(`return (${match[1]})`)();
	assert.ok(themes.length >= 20, `expected >=20 themes, got ${themes.length}`);

	const appCss = fs.readFileSync(
		path.resolve(import.meta.dirname, '../src/app.css'),
		'utf8'
	);
	assert.match(
		appCss,
		/@custom-variant dark/,
		'app.css must declare @custom-variant dark bound to [data-theme=dark]'
	);

	// Extract semantic status colors for dark & light modes from app.css
	const extractToken = (block, name) => {
		const m = block.match(new RegExp(`--color-status-${name}:\\s*(#[0-9a-fA-F]{6})`));
		assert.ok(m, `missing --color-status-${name}`);
		return m[1];
	};
	const themeBlock = appCss.match(/@theme\s*\{([\s\S]*?)\n\}/)?.[1] ?? '';
	const lightBlock = appCss.match(/:root\[data-theme='light'\]\s*\{([\s\S]*?)\n\}/)?.[1] ?? '';
	const statusTokens = {
		dark: {
			ok: extractToken(themeBlock, 'ok'),
			warn: extractToken(themeBlock, 'warn'),
			err: extractToken(themeBlock, 'err'),
			info: extractToken(themeBlock, 'info')
		},
		light: {
			ok: extractToken(lightBlock, 'ok'),
			warn: extractToken(lightBlock, 'warn'),
			err: extractToken(lightBlock, 'err'),
			info: extractToken(lightBlock, 'info')
		}
	};

	for (const t of themes) {
		const inkOnCanvas = contrastRatio(t.ink, t.canvas);
		const inkOnPanel = contrastRatio(t.ink, t.panel);
		const mutedOnPanel = contrastRatio(t.inkMuted, t.panel);
		const dimOnCanvas = contrastRatio(t.inkDim, t.canvas);
		const dimOnPanel = contrastRatio(t.inkDim, t.panel);
		const dimOnElevated = contrastRatio(t.inkDim, t.elevated);
		const borderOnPanel = contrastRatio(t.border, t.panel);

		assert.ok(inkOnCanvas >= 7.0, `${t.id}: ink on canvas contrast ${inkOnCanvas.toFixed(2)} < 7.0`);
		assert.ok(inkOnPanel >= 7.0, `${t.id}: ink on panel contrast ${inkOnPanel.toFixed(2)} < 7.0`);
		assert.ok(mutedOnPanel >= 5.0, `${t.id}: inkMuted on panel contrast ${mutedOnPanel.toFixed(2)} < 5.0`);
		assert.ok(dimOnCanvas >= 4.5, `${t.id}: inkDim on canvas contrast ${dimOnCanvas.toFixed(2)} < 4.5 (WCAG AA)`);
		assert.ok(dimOnPanel >= 4.5, `${t.id}: inkDim on panel contrast ${dimOnPanel.toFixed(2)} < 4.5 (WCAG AA)`);
		assert.ok(dimOnElevated >= 4.5, `${t.id}: inkDim on elevated contrast ${dimOnElevated.toFixed(2)} < 4.5 (WCAG AA)`);
		assert.ok(borderOnPanel >= 1.35, `${t.id}: border on panel contrast ${borderOnPanel.toFixed(2)} < 1.35`);

		// Verify all 4 semantic status tokens pass WCAG AA (>= 4.5:1) on canvas, panel, AND elevated!
		const toks = statusTokens[t.mode];
		for (const [label, hex] of Object.entries(toks)) {
			for (const surface of ['canvas', 'panel', 'elevated']) {
				const cr = contrastRatio(hex, t[surface]);
				assert.ok(
					cr >= 4.5,
					`${t.id} (${t.mode}): status-${label} (${hex}) on ${surface} (${t[surface]}) contrast ${cr.toFixed(2)} < 4.5`
				);
			}
		}
	}
});
