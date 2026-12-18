import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import {
	AttachmentError,
	detectDocumentMime,
	detectRasterMime,
	getRegisteredAttachment,
	saveAttachment
} from '../attachments.mjs';

// Minimal valid 1x1 PNG bytes
const PNG_1X1_B64 =
	'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=';

test('detectRasterMime identifies PNG, JPEG, GIF, and WebP signatures', () => {
	assert.equal(detectRasterMime(Buffer.from(PNG_1X1_B64, 'base64')), 'image/png');
	assert.equal(detectRasterMime(Buffer.from([0xff, 0xd8, 0xff, 0xe0, 0, 0, 0, 0, 0, 0, 0, 0])), 'image/jpeg');
	assert.equal(detectRasterMime(Buffer.from('GIF89a0000000000')), 'image/gif');
	assert.equal(detectRasterMime(Buffer.from('RIFF\x00\x00\x00\x00WEBP')), 'image/webp');
	assert.equal(detectRasterMime(Buffer.from('plain text file!!')), null);
});

test('saveAttachment writes PNG into <cwd>/.lattice/attachments with .gitignore and registers preview ID', () => {
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-att-test-'));
	try {
		const saved = saveAttachment({
			cwd: dir,
			contentType: 'image/png',
			dataBase64: PNG_1X1_B64,
			name: 'screenshot.png'
		});
		assert.ok(saved.path.startsWith(path.join(dir, '.lattice', 'attachments')));
		assert.ok(saved.path.endsWith('.png'));
		assert.equal(saved.mime, 'image/png');
		assert.equal(fs.existsSync(saved.path), true);

		const gitignore = fs.readFileSync(path.join(dir, '.lattice', 'attachments', '.gitignore'), 'utf8');
		assert.equal(gitignore, '*\n');

		const reg = getRegisteredAttachment(saved.id);
		assert.equal(reg?.path, saved.path);
	} finally {
		fs.rmSync(dir, { recursive: true, force: true });
	}
});

test('saveAttachment rejects spoofed raster claim with HTTP 400', () => {
	assert.throws(
		() =>
			saveAttachment({
				cwd: os.tmpdir(),
				contentType: 'image/png',
				dataBase64: Buffer.from('definitely not a png').toString('base64'),
				name: 'fake.png'
			}),
		(err) => err instanceof AttachmentError && err.status === 400 && err.code === 'invalid_image'
	);
});

test('saveAttachment falls back cleanly when cwd is root /', () => {
	const saved = saveAttachment({
		cwd: '/',
		contentType: 'image/png',
		dataBase64: PNG_1X1_B64,
		name: 'root-cwd.png'
	});
	try {
		assert.ok(saved.path.startsWith(os.tmpdir()));
		assert.equal(fs.existsSync(saved.path), true);
	} finally {
		fs.rmSync(saved.path, { force: true });
	}
});

test('saveAttachment handles PDF, SVG, JSON, CSV, Markdown, and rejects spoofed PDF', () => {
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-att-types-'));
	try {
		const pdfBytes = Buffer.from('%PDF-1.4\n1 0 obj<<>>endobj\n%%EOF\n');
		assert.equal(detectDocumentMime(pdfBytes), 'application/pdf');
		const savedPdf = saveAttachment({
			cwd: dir,
			contentType: 'application/pdf',
			dataBase64: pdfBytes.toString('base64'),
			name: 'spec-sheet.pdf'
		});
		assert.equal(savedPdf.mime, 'application/pdf');
		assert.ok(savedPdf.path.endsWith('.pdf'));
		assert.ok(path.basename(savedPdf.path).startsWith('spec-sheet-'));

		const svgBytes = Buffer.from('<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"></svg>');
		assert.equal(detectDocumentMime(svgBytes), 'image/svg+xml');
		const savedSvg = saveAttachment({
			cwd: dir,
			contentType: 'application/octet-stream',
			dataBase64: svgBytes.toString('base64'),
			name: 'diagram.svg'
		});
		assert.equal(savedSvg.mime, 'image/svg+xml');
		assert.ok(savedSvg.path.endsWith('.svg'));

		const savedJson = saveAttachment({
			cwd: dir,
			contentType: '',
			dataBase64: Buffer.from('{"ok":true}\n').toString('base64'),
			name: 'payload.json'
		});
		assert.equal(savedJson.mime, 'application/json');
		assert.ok(savedJson.path.endsWith('.json'));

		const savedMd = saveAttachment({
			cwd: dir,
			contentType: 'application/octet-stream',
			dataBase64: Buffer.from('# Notes\nhello\n').toString('base64'),
			name: 'notes.md'
		});
		assert.equal(savedMd.mime, 'text/markdown');

		const savedNamedPng = saveAttachment({
			cwd: dir,
			contentType: 'image/png',
			dataBase64: PNG_1X1_B64,
			name: 'architecture.png'
		});
		assert.ok(path.basename(savedNamedPng.path).startsWith('architecture-'));

		assert.throws(
			() =>
				saveAttachment({
					cwd: dir,
					contentType: 'application/pdf',
					dataBase64: Buffer.from('not a pdf at all').toString('base64'),
					name: 'fake.pdf'
				}),
			(err) => err instanceof AttachmentError && err.status === 400 && err.code === 'invalid_pdf'
		);
	} finally {
		fs.rmSync(dir, { recursive: true, force: true });
	}
});

test('chunked binary upload streams multi-MB MP4 videos losslessly through parallel 768 KiB chunks', async () => {
	const {
		startChunkedUpload,
		appendUploadChunkStream,
		finishChunkedUploadAsync,
		saveAttachmentStream,
		detectDocumentMime
	} = await import('../attachments.mjs');
	const { Readable } = await import('node:stream');
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-att-chunk-'));
	try {
		// Construct a 2.4 MiB synthetic MP4 (`....ftypisom`) buffer with unique per-chunk markers
		const totalSize = 2 * 1024 * 1024 + 400 * 1024;
		const videoBuf = Buffer.alloc(totalSize, 0x42);
		Buffer.from([0x00, 0x00, 0x00, 0x18, 0x66, 0x74, 0x79, 0x70, 0x69, 0x73, 0x6f, 0x6d]).copy(videoBuf, 0);
		for (let p = 512; p < totalSize; p += 4096) videoBuf[p] = p & 0xff;
		assert.equal(detectDocumentMime(videoBuf.subarray(0, 64)), 'video/mp4');

		const started = startChunkedUpload({
			cwd: dir,
			name: 'screen-recording.mp4',
			contentType: 'video/mp4',
			totalSize
		});
		assert.equal(started.chunk_bytes, 768 * 1024);
		assert.equal(started.parallel, true);

		// Send chunks OUT OF ORDER concurrently (last chunk first!) to prove parallel pwrite & head capture
		const chunks = [];
		for (let offset = 0; offset < totalSize; offset += started.chunk_bytes) {
			chunks.push({ offset, end: Math.min(totalSize, offset + started.chunk_bytes) });
		}
		chunks.reverse();
		await Promise.all(
			chunks.map(({ offset, end }) =>
				appendUploadChunkStream(
					started.upload_id,
					Readable.from([videoBuf.subarray(offset, end)]),
					offset
				)
			)
		);
		const saved = await finishChunkedUploadAsync(started.upload_id);
		assert.equal(saved.mime, 'video/mp4');
		assert.equal(saved.size, totalSize);
		assert.ok(saved.path.endsWith('.mp4'));
		assert.equal(Buffer.compare(fs.readFileSync(saved.path), videoBuf), 0);

		// Also verify single-shot zero-copy stream upload
		const pngBuf = Buffer.from(PNG_1X1_B64, 'base64');
		const streamed = await saveAttachmentStream(Readable.from([pngBuf]), {
			cwd: dir,
			name: 'clip.png',
			contentType: 'image/png'
		});
		assert.equal(streamed.mime, 'image/png');
		assert.equal(streamed.size, pngBuf.length);
		assert.equal(Buffer.compare(fs.readFileSync(streamed.path), pngBuf), 0);
	} finally {
		fs.rmSync(dir, { recursive: true, force: true });
	}
});

test('bulk STORE ZIP packing & safe server extraction handles 200 mixed-format documents and blocks Zip-Slip', async () => {
	const { saveAttachmentStream } = await import('../attachments.mjs');
	const { buildStoreZipBytes } = await import('../src/lib/terminal/zip-bundle.ts');
	const { Readable } = await import('node:stream');
	const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'lattice-att-bulk-'));
	try {
		const pngBytes = new Uint8Array(Buffer.from(PNG_1X1_B64, 'base64'));
		const entries = [];
		const exts = ['txt', 'md', 'json', 'csv', 'pdf', 'svg', 'png', 'ts'];
		for (let i = 0; i < 200; i++) {
			const ext = exts[i % exts.length];
			const folder = `group-${Math.floor(i / 50) + 1}`;
			let bytes;
			if (ext === 'png') bytes = pngBytes;
			else if (ext === 'pdf') bytes = new Uint8Array(Buffer.from(`%PDF-1.4\n%% doc ${i}\n%%EOF\n`));
			else if (ext === 'json') bytes = new Uint8Array(Buffer.from(JSON.stringify({ idx: i, ok: true })));
			else bytes = new Uint8Array(Buffer.from(`Document #${i} (${ext}) content line\n`));
			entries.push({ path: `${folder}/doc-${String(i + 1).padStart(3, '0')}.${ext}`, bytes });
		}
		// Include a traversal attempt; sanitizer must keep it strictly inside destDir
		entries.push({ path: '../../escape-attempt/evil.txt', bytes: new Uint8Array(Buffer.from('safe')) });

		const zipBytes = buildStoreZipBytes(entries);
		const saved = await saveAttachmentStream(Readable.from([Buffer.from(zipBytes)]), {
			cwd: dir,
			name: 'batch-201-files.zip',
			contentType: 'application/zip',
			extractZip: true
		});

		assert.equal(saved.file_count, 201);
		assert.ok(saved.extracted_dir && fs.existsSync(saved.extracted_dir));
		assert.ok(saved.manifest_path && fs.existsSync(saved.manifest_path));
		const manifest = fs.readFileSync(saved.manifest_path, 'utf8');
		assert.ok(manifest.includes('201 files'));
		assert.ok(fs.existsSync(path.join(saved.extracted_dir, 'group-4/doc-200.ts')));
		// Traversal attempt was safely confined inside extracted_dir, NOT outside!
		assert.equal(fs.existsSync(path.join(dir, 'escape-attempt')), false);
		assert.ok(fs.existsSync(path.join(saved.extracted_dir, 'escape-attempt/evil.txt')));
	} finally {
		fs.rmSync(dir, { recursive: true, force: true });
	}
});
