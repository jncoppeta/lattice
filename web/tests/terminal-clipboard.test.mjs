import assert from 'node:assert/strict';
import test from 'node:test';
import {
	createPasteDeduper,
	decodeOsc52Payload,
	extractClipboardFiles,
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

	// One pasted image is exposed twice. Each lookup stamps lastModified with "now",
	// so a clock tick between them must not upload the image a second time.
	const bytes = new Uint8Array([1, 2, 3, 4]);
	const fromItems = new File([bytes], 'image.png', { type: 'image/png', lastModified: 1_700_000_000_000 });
	const fromFiles = new File([bytes], 'image.png', { type: 'image/png', lastModified: 1_700_000_000_001 });
	const once = extractClipboardFiles({
		items: [{ kind: 'file', getAsFile: () => fromItems }],
		files: [fromFiles]
	});
	assert.equal(once.length, 1);
	assert.equal(once[0], fromItems);

	// Screenshot tools that only fill `files` still attach that image.
	const filesOnly = extractClipboardFiles({
		items: [{ kind: 'string', getAsFile: () => null }],
		files: [fromFiles]
	});
	assert.equal(filesOnly.length, 1);
	assert.equal(filesOnly[0], fromFiles);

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

test('multi-MIME single copied image collapses to one PNG and repeat paste deduper blocks rapid duplicates', () => {
	const pngBytes = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 1, 2, 3]);
	const tiffBytes = new Uint8Array([0x49, 0x49, 0x2a, 0x00, 4, 5, 6, 7]);
	const jpgBytes = new Uint8Array([0xff, 0xd8, 0xff, 0xe0, 8, 9]);
	const fTiff = new File([tiffBytes], 'image.tiff', { type: 'image/tiff', lastModified: 1000 });
	const fJpg = new File([jpgBytes], 'image.jpg', { type: 'image/jpeg', lastModified: 1001 });
	const fPng = new File([pngBytes], 'image.png', { type: 'image/png', lastModified: 1002 });

	const collapsed = extractClipboardFiles({
		items: [
			{ kind: 'file', getAsFile: () => fTiff },
			{ kind: 'file', getAsFile: () => fJpg },
			{ kind: 'file', getAsFile: () => fPng }
		],
		files: [fTiff, fJpg, fPng]
	});
	assert.equal(collapsed.length, 1);
	assert.equal(collapsed[0].type, 'image/png');

	const a = new File([pngBytes], 'diagram-a.png', { type: 'image/png' });
	const b = new File([jpgBytes], 'diagram-b.jpg', { type: 'image/jpeg' });
	const multi = extractClipboardFiles({
		items: [
			{ kind: 'file', getAsFile: () => a },
			{ kind: 'file', getAsFile: () => b }
		],
		files: [a, b]
	});
	assert.equal(multi.length, 2);

	const isDup = createPasteDeduper(650);
	assert.equal(isDup([fPng], 10_000), false);
	assert.equal(isDup([fPng], 10_200), true);
	assert.equal(isDup([fPng], 10_649), true);
	assert.equal(isDup([fPng], 10_700), false);
});
