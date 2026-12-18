import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import {
	AttachmentError,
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
