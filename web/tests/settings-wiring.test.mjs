import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import {
	buildAgentLaunchArgs,
	shellQuoteArg,
	validateLaunchArgs
} from '../src/lib/agent-launch.ts';
import {
	buildWebhookRequest,
	createAlertWebhookDispatcher,
	normalizeWebhookConfig,
	shouldDispatchWebhookEvent
} from '../alert-webhook.mjs';
import {
	formatRecordedChord,
	matchAppShortcut,
	parseShortcutChord
} from '../src/lib/shortcuts.ts';

test('shortcuts parser and matcher handle defaults, custom overrides, disabled bindings, and IME guard', () => {
	assert.deepEqual(parseShortcutChord('Mod+Shift+,'), {
		mod: true,
		shift: true,
		alt: false,
		key: ','
	});

	// Default bindings
	assert.equal(
		matchAppShortcut({ key: 'k', code: 'KeyK', ctrlKey: true, metaKey: false, shiftKey: false, altKey: false, isComposing: false }),
		'palette'
	);
	assert.equal(
		matchAppShortcut({ key: '.', code: 'Period', ctrlKey: true, metaKey: false, shiftKey: false, altKey: false, isComposing: false }),
		'palette'
	);
	assert.equal(
		matchAppShortcut({ key: '<', code: 'Comma', ctrlKey: true, metaKey: false, shiftKey: true, altKey: false, isComposing: false }),
		'settings'
	);
	assert.equal(
		matchAppShortcut({ key: 'b', code: 'KeyB', ctrlKey: false, metaKey: true, shiftKey: false, altKey: false, isComposing: false }),
		'toggle-sidebar'
	);
	assert.equal(
		matchAppShortcut({ key: 'ArrowUp', code: 'ArrowUp', ctrlKey: true, metaKey: false, shiftKey: true, altKey: false, isComposing: false }),
		'previous-pane'
	);

	// Custom override
	assert.equal(
		matchAppShortcut(
			{ key: 'p', code: 'KeyP', ctrlKey: true, metaKey: false, shiftKey: true, altKey: false, isComposing: false },
			{ palette: 'Mod+Shift+P' }
		),
		'palette'
	);
	// Old binding no longer triggers when overridden
	assert.equal(
		matchAppShortcut(
			{ key: 'k', code: 'KeyK', ctrlKey: true, metaKey: false, shiftKey: false, altKey: false, isComposing: false },
			{ palette: 'Mod+Shift+P' }
		),
		null
	);

	// Disabled binding (null)
	assert.equal(
		matchAppShortcut(
			{ key: 'b', code: 'KeyB', ctrlKey: true, metaKey: false, shiftKey: false, altKey: false, isComposing: false },
			{ 'toggle-sidebar': null }
		),
		null
	);

	// IME composing is ignored
	assert.equal(
		matchAppShortcut({ key: 'k', code: 'KeyK', ctrlKey: true, metaKey: false, shiftKey: false, altKey: false, isComposing: true }),
		null
	);

	assert.equal(
		formatRecordedChord({ key: 'P', code: 'KeyP', ctrlKey: true, metaKey: false, shiftKey: true, altKey: false }),
		'Mod+Shift+P'
	);
});

test('agent launch args match Ovis/Herdr verified CLI flags and reject unsafe MCP/control args', () => {
	assert.deepEqual(buildAgentLaunchArgs('sh', { agentPermissions: { codex: 'fullAccess' } }), []);

	assert.deepEqual(
		buildAgentLaunchArgs('codex', {
			agentPermissions: { codex: 'fullAccess' },
			agentModels: { codex: 'gpt-5.4' },
			agentEfforts: { codex: 'high' }
		}),
		['--sandbox', 'danger-full-access', '--ask-for-approval', 'never', '--model', 'gpt-5.4', '-c', 'model_reasoning_effort=high']
	);

	assert.deepEqual(
		buildAgentLaunchArgs('claude', {
			agentPermissions: { claude: 'acceptEdits' },
			agentModels: { claude: 'opus' },
			agentEfforts: { claude: 'max' }
		}),
		['--permission-mode', 'acceptEdits', '--model', 'opus', '--effort', 'max']
	);

	assert.deepEqual(
		buildAgentLaunchArgs('opencode', {
			agentPermissions: { opencode: 'auto' },
			agentModels: { opencode: 'claude-sonnet-4' }
		}),
		['--auto', '--model', 'claude-sonnet-4']
	);

	assert.deepEqual(
		buildAgentLaunchArgs('grok', { agentPermissions: { grok: 'bypass' }, agentModels: { grok: 'grok-4' } }),
		['--permission-mode', 'bypassPermissions', '--model', 'grok-4']
	);

	assert.deepEqual(
		buildAgentLaunchArgs('agy', { agentPermissions: { agy: 'auto' }, agentModels: { agy: 'gemini-neon-high' }, agentEfforts: { agy: 'xhigh' } }),
		['--dangerously-skip-permissions', '--model', 'gemini-neon-high', '--effort', 'xhigh']
	);

	assert.deepEqual(
		buildAgentLaunchArgs('gemini', { agentPermissions: { gemini: 'auto' }, agentModels: { gemini: 'gemini-2.5-pro' } }),
		['--approval-mode', 'yolo', '--model', 'gemini-2.5-pro']
	);

	assert.throws(() => validateLaunchArgs(['--mcp-config', '/tmp/x']), /Disallowed launch argument/i);
	assert.throws(() => validateLaunchArgs(['bad\narg']), /control characters/i);
	assert.equal(shellQuoteArg("a'b"), "'a'\\''b'");
});

test('alert webhook dispatcher filters events accurately and dispatches on real agent status transitions', async () => {
	const cfg = normalizeWebhookConfig({
		kind: 'slack',
		url: 'https://hooks.example.test/services/123',
		events: { input: true, permission: false, done: 'long', error: true }
	});
	assert.equal(shouldDispatchWebhookEvent(cfg, { kind: 'blocked', subtype: 'input' }), true);
	assert.equal(shouldDispatchWebhookEvent(cfg, { kind: 'blocked', subtype: 'permission' }), false);
	assert.equal(shouldDispatchWebhookEvent(cfg, { kind: 'done', duration_ms: 15_000 }), false);
	assert.equal(shouldDispatchWebhookEvent(cfg, { kind: 'done', duration_ms: 65_000 }), true);
	assert.equal(shouldDispatchWebhookEvent(cfg, { kind: 'error' }), true);

	const ntfyReq = buildWebhookRequest(
		normalizeWebhookConfig({ kind: 'ntfy', url: 'https://ntfy.sh/test-topic' }),
		{ kind: 'blocked', title: 'Lattice', text: 'Needs input' }
	);
	assert.equal(ntfyReq.headers.Priority, 'high');
	assert.equal(ntfyReq.body, 'Needs input');

	const discordReq = buildWebhookRequest(
		normalizeWebhookConfig({ kind: 'discord', url: 'https://discord.test/wh' }),
		{ kind: 'done', text: 'Done!' }
	);
	assert.deepEqual(JSON.parse(discordReq.body), {
		content: 'Done!',
		allowed_mentions: { parse: [] }
	});

	// End-to-end status transition dispatch into mock fetch
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-wh-'));
	const whFile = path.join(tmpDir, 'alert-webhook.json');
	const delivered = [];
	const dispatcher = createAlertWebhookDispatcher({
		webhookFile: whFile,
		fetchImpl: async (url, init) => {
			delivered.push({ url, body: init.body, headers: init.headers });
			return { ok: true, status: 200 };
		}
	});
	dispatcher.writeConfig(
		normalizeWebhookConfig({
			kind: 'json',
			url: 'https://alerts.example.test/hook',
			events: { input: true, permission: true, done: 'always', error: true }
		})
	);
	// Seed working -> transition to blocked -> should dispatch
	dispatcher.onStatusesChanged({ 'pane-1': { state: 'working' } }, 1000);
	dispatcher.onStatusesChanged({ 'pane-1': { state: 'blocked', kind: 'input', message: 'Approve deploy?' } }, 2500);
	await new Promise((r) => setTimeout(r, 30));
	assert.equal(delivered.length, 1);
	const payload = JSON.parse(delivered[0].body);
	assert.equal(payload.kind, 'blocked');
	assert.match(payload.text, /Approve deploy\?/);
	fs.rmSync(tmpDir, { recursive: true, force: true });
});
