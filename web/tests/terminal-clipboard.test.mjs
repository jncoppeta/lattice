import assert from 'node:assert/strict';
import test from 'node:test';
import {
	decodeOsc52Payload,
	extractClipboardFiles,
	formatChatAttachmentPrompt,
	formatFileSize,
	formatTerminalAttachmentPaths,
	normalizeCopiedNewlines,
	prepareTerminalPaste,
	quotePosixPaths,
	restoreParagraphBreaks,
	shouldPreferClipboardFiles,
	stripPasteMarkers
} from '../src/lib/terminal/clipboard.ts';

test('stripPasteMarkers strips direct and nested bracketed paste escape sequences', () => {
	assert.equal(stripPasteMarkers('hello\x1b[201~world'), 'helloworld');
	assert.equal(stripPasteMarkers('\x1b[200~abc\x1b[201~'), 'abc');
	// Nested injection attempt that forms \x1b[201~ after a single pass
	const nested = 'before\x1b[20\x1b[201~1~after';
	assert.equal(stripPasteMarkers(nested), 'beforeafter');
});

test('prepareTerminalPaste wraps safely when bracketed paste mode is enabled', () => {
	assert.equal(prepareTerminalPaste('line1\nline2', false), 'line1\rline2');
	assert.equal(
		prepareTerminalPaste('line1\r\nline2', true),
		'\x1b[200~line1\rline2\x1b[201~'
	);
	assert.equal(
		prepareTerminalPaste('safe\x1b[201~rm -rf /', true),
		'\x1b[200~saferm -rf /\x1b[201~'
	);
});

test('quotePosixPaths quotes spaces/apostrophes and rejects newlines', () => {
	assert.equal(
		quotePosixPaths(["/tmp/a b/c'd.png", '/tmp/x.png']),
		"'/tmp/a b/c'\\''d.png' '/tmp/x.png' "
	);
	assert.throws(() => quotePosixPaths(['/tmp/bad\npath.png']));
});

test('formatChatAttachmentPrompt appends @path mentions with trailing space', () => {
	assert.equal(
		formatChatAttachmentPrompt('describe this', ['/repo/.lattice/attachments/a.png']),
		'describe this @/repo/.lattice/attachments/a.png '
	);
	assert.equal(
		formatChatAttachmentPrompt('', ['/repo/.lattice/attachments/a.png']),
		'@/repo/.lattice/attachments/a.png '
	);
});

test('decodeOsc52Payload decodes UTF-8 base64 and ignores queries', () => {
	const b64 = Buffer.from('copied from opencode ✓', 'utf8').toString('base64');
	assert.equal(decodeOsc52Payload(`c;${b64}`), 'copied from opencode ✓');
	assert.equal(decodeOsc52Payload('c;?'), null);
	assert.equal(decodeOsc52Payload('malformed'), null);
});

test('normalizeCopiedNewlines converts CRLF and stray CR into LF', () => {
	assert.equal(normalizeCopiedNewlines('a\r\nb\rc\n\nd'), 'a\nb\nc\n\nd');
});

test('restoreParagraphBreaks restores blank paragraph lines stripped by OpenCode OSC 52 without double-spacing lists', () => {
	const screen = [
		'  A lighthouse keeper named Mara kept the lamp burning for thirty years,        Context',
		'  saved.                                                                        MCP',
		'                                                                                chrome-devtools',
		'  Every night she climbed the spiral stairs and trimmed the wick.               mem0',
		'  She kept them all in a shed she called the museum of almost.                  osv',
		'                                                                                repomap',
		'  One gray dawn, a young sailor climbed the hill.                               resend',
		'  - item one',
		'  - item two'
	];
	const osc52 =
		'A lighthouse keeper named Mara kept the lamp burning for thirty years, saved.\n' +
		'Every night she climbed the spiral stairs and trimmed the wick. She kept them all in a shed she called the museum of almost.\n' +
		'One gray dawn, a young sailor climbed the hill.\n' +
		'- item one\n' +
		'- item two';
	const restored = restoreParagraphBreaks(osc52, screen);
	assert.equal(
		restored,
		'A lighthouse keeper named Mara kept the lamp burning for thirty years, saved.\n\n' +
			'Every night she climbed the spiral stairs and trimmed the wick. She kept them all in a shed she called the museum of almost.\n\n' +
			'One gray dawn, a young sailor climbed the hill.\n' +
			'- item one\n' +
			'- item two'
	);
});

test('formatTerminalAttachmentPaths leaves safe paths unquoted and quotes spaces/metachars', () => {
	assert.equal(
		formatTerminalAttachmentPaths(['/repo/.lattice/attachments/paste-1.png']),
		'/repo/.lattice/attachments/paste-1.png '
	);
	assert.equal(
		formatTerminalAttachmentPaths(["/tmp/my file/a'b.pdf", '/tmp/ok.json']),
		"'/tmp/my file/a'\\''b.pdf' /tmp/ok.json "
	);
	assert.throws(() => formatTerminalAttachmentPaths(['/tmp/evil\nrm -rf /']));
});

test('formatChatAttachmentPrompt adapts cleanly for Grok/Codex vs OpenCode/Claude/AGY', () => {
	assert.equal(
		formatChatAttachmentPrompt('inspect this', ['/repo/.lattice/attachments/a.png'], 'opencode'),
		'inspect this @/repo/.lattice/attachments/a.png '
	);
	assert.equal(
		formatChatAttachmentPrompt('inspect this', ['/repo/.lattice/attachments/a.png'], 'grok'),
		'inspect this /repo/.lattice/attachments/a.png '
	);
	assert.equal(
		formatChatAttachmentPrompt('inspect this', ['/repo/.lattice/attachments/a.png'], 'codex'),
		'inspect this /repo/.lattice/attachments/a.png '
	);
});

test('extractClipboardFiles and shouldPreferClipboardFiles handle images, files, URLs, and spreadsheet text', () => {
	const png = new File([new Uint8Array([1, 2, 3])], 'shot.png', { type: 'image/png', lastModified: 10 });
	const unnamed = new File([new Uint8Array([4, 5])], '', { type: 'image/webp', lastModified: 20 });
	const pdf = new File([new Uint8Array([6, 7])], 'report.pdf', { type: 'application/pdf', lastModified: 30 });

	const extracted = extractClipboardFiles({
		items: [
			{ kind: 'string', getAsFile: () => null },
			{ kind: 'file', getAsFile: () => png },
			{ kind: 'file', getAsFile: () => unnamed }
		],
		files: [png]
	});
	assert.equal(extracted.length, 2);
	assert.equal(extracted[0].name, 'shot.png');
	assert.equal(extracted[1].name, 'clipboard.webp');

	// Pure image paste
	assert.equal(shouldPreferClipboardFiles({ getData: () => '' }, [png]), true);
	// Browser "Copy image" with image URL or filename in text/plain
	assert.equal(
		shouldPreferClipboardFiles({ getData: (t) => (t === 'text/plain' ? 'https://example.com/shot.png' : '') }, [png]),
		true
	);
	assert.equal(
		shouldPreferClipboardFiles({ getData: (t) => (t === 'text/plain' ? 'shot.png' : '') }, [png]),
		true
	);
	// Copied non-image file from file manager
	assert.equal(
		shouldPreferClipboardFiles({ getData: (t) => (t === 'text/plain' ? 'report.pdf' : '') }, [pdf]),
		true
	);
	// Spreadsheet copy (multi-row tabular text + table HTML + auxiliary PNG snapshot) keeps text paste!
	assert.equal(
		shouldPreferClipboardFiles(
			{
				getData: (t) =>
					t === 'text/plain' ? 'a\tb\n1\t2' : t === 'text/html' ? '<table><tr><td>a</td></tr></table>' : ''
			},
			[png]
		),
		false
	);
	assert.equal(formatFileSize(512), '512 B');
	assert.equal(formatFileSize(2048), '2.0 KB');
	assert.equal(formatFileSize(3 * 1024 * 1024), '3.0 MB');
});
