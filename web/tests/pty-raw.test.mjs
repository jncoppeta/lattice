import assert from 'node:assert/strict';
import test from 'node:test';
import {
	PtyFrameParser,
	PtyFrameType,
	WsFrameParser,
	decodeScreenSnapshotToAnsi,
	encodePtyFrame,
	encodeWsFrame,
	resolvePaneTarget
} from '../pty-raw.mjs';

test('PtyFrame encode/decode round-trip across chunked buffers', () => {
	const f1 = encodePtyFrame(PtyFrameType.PtyOutput, Buffer.from('\x1b[32mhello\x1b[0m'), 1);
	const f2 = encodePtyFrame(PtyFrameType.AuthOk, Buffer.from('{"ok":true}'), 1);
	const combined = Buffer.concat([f1, f2]);

	const parser = new PtyFrameParser();
	const out = [];
	// Feed in tiny 3-byte chunks to verify streaming reassembly
	for (let i = 0; i < combined.length; i += 3) {
		out.push(...parser.push(combined.subarray(i, i + 3)));
	}
	assert.equal(out.length, 2);
	assert.equal(out[0].frameType, PtyFrameType.PtyOutput);
	assert.equal(out[0].payload.toString('utf8'), '\x1b[32mhello\x1b[0m');
	assert.equal(out[1].frameType, PtyFrameType.AuthOk);
	assert.equal(out[1].payload.toString('utf8'), '{"ok":true}');
});

test('decodeScreenSnapshotToAnsi decodes fast-path ASCII and TrueColor styled cells', () => {
	// Build a 1-row, 2-cell binary snapshot: cell 0 = bold RGB(10,20,30) 'A', cell 1 = fast-path 'B'
	const parts = [];
	const hdr = Buffer.alloc(10);
	hdr.writeUInt16BE(80, 0); // cols
	hdr.writeUInt16BE(24, 2); // rows
	hdr.writeUInt16BE(2, 4); // cursor_x
	hdr.writeUInt16BE(0, 6); // cursor_y
	hdr.writeUInt16BE(1, 8); // num_rows
	parts.push(hdr);

	const rowHdr = Buffer.alloc(2);
	rowHdr.writeUInt16BE(2, 0); // 2 cells
	parts.push(rowHdr);

	// Styled cell: flags=1 (bold), fg=RGB(10,20,30), bg=Default(0), len=1, 'A'
	parts.push(Buffer.from([0x01, 2, 10, 20, 30, 0, 1, 0x41]));
	// Fast-path plain ASCII 'B' (0x80 | 0x42)
	parts.push(Buffer.from([0x80 | 0x42]));

	const decoded = decodeScreenSnapshotToAnsi(Buffer.concat(parts));
	assert.ok(decoded);
	assert.equal(decoded.cols, 80);
	assert.equal(decoded.rows, 24);
	assert.equal(decoded.cursorX, 2);
	assert.equal(decoded.cursorY, 0);
	assert.ok(decoded.ansi.includes('\x1b[0;1;38;2;10;20;30mA'));
	assert.ok(decoded.ansi.includes('\x1b[0mB'));
	assert.ok(decoded.ansi.endsWith('\x1b[1;3H'));
});

test('WsFrameParser decodes masked client frames cleanly', () => {
	const payload = Buffer.from('{"type":"input","data":"hi"}');
	const mask = Buffer.from([0x12, 0x34, 0x56, 0x78]);
	const masked = Buffer.alloc(payload.length);
	for (let i = 0; i < payload.length; i++) masked[i] = payload[i] ^ mask[i & 3];
	const raw = Buffer.concat([Buffer.from([0x81, 0x80 | payload.length]), mask, masked]);

	const parser = new WsFrameParser();
	const frames = parser.push(raw);
	assert.equal(frames.length, 1);
	assert.equal(frames[0].opcode, 0x1);
	assert.equal(frames[0].payload.toString('utf8'), '{"type":"input","data":"hi"}');

	const serverFrame = encodeWsFrame(0x1, 'ok');
	assert.equal(serverFrame[0], 0x81);
	assert.equal(serverFrame[1], 2);
});

test('resolvePaneTarget resolves canonical w:t:p, 1-based positional 1:2:1, Herdr w1:p6, names, and seat_id', () => {
	const doc = {
		workspaces: [
			{
				id: 'w1',
				name: 'machine',
				cwd: '/home/user',
				tabs: [
					{
						id: 't1',
						name: 'shell',
						panes: [{ id: 'p1', seat_id: 'pane-1', cwd: '/home/user', program: 'sh' }]
					},
					{
						id: 't5',
						name: 'Claude',
						panes: [{ id: 'p6', seat_id: 'pane-6', cwd: '/repo', program: 'claude' }]
					}
				]
			},
			{
				id: 'w2',
				name: 'restore-check',
				cwd: '/home/user',
				tabs: [
					{
						id: 't2',
						name: 'shell',
						focused: 1,
						panes: [
							{ id: 'p2', seat_id: 'pane-2', cwd: '/home/user', program: 'sh' },
							{ id: 'p5', seat_id: 'pane-5', cwd: '/home/user', program: 'sh' }
						]
					}
				]
			}
		]
	};

	// Canonical 3-part stable ID
	const r1 = resolvePaneTarget(doc, 'w1:t5:p6');
	assert.equal(r1?.seat_id, 'pane-6');
	assert.equal(r1?.target, 'w1:t5:p6');
	assert.equal(r1?.position, '1:2:1');
	assert.equal(r1?.program, 'claude');

	// 1-based visual positional coordinate (workspace 1, tab 2 = Claude t5, pane 1 = p6)
	const rPos = resolvePaneTarget(doc, '1:2:1');
	assert.equal(rPos?.seat_id, 'pane-6');
	assert.equal(rPos?.target, 'w1:t5:p6');
	assert.equal(rPos?.position, '1:2:1');

	// 1-based positional coordinate into split pane #2 (workspace 2, tab 1, pane 2 = p5)
	const rSplit = resolvePaneTarget(doc, '2:1:2');
	assert.equal(rSplit?.seat_id, 'pane-5');
	assert.equal(rSplit?.target, 'w2:t2:p5');

	// Herdr 2-part workspace:pane ID
	const rHerdr = resolvePaneTarget(doc, 'w1:p6');
	assert.equal(rHerdr?.seat_id, 'pane-6');

	// 2-part workspace:tab resolves to focused pane (focused=1 -> pane-5)
	const rTab = resolvePaneTarget(doc, 'w2:t2');
	assert.equal(rTab?.seat_id, 'pane-5');

	// Named workspace:tab and unique agent/tab name
	assert.equal(resolvePaneTarget(doc, 'machine:Claude')?.seat_id, 'pane-6');
	assert.equal(resolvePaneTarget(doc, 'Claude')?.seat_id, 'pane-6');

	// Direct seat_id and fallback numeric ID
	assert.equal(resolvePaneTarget(doc, 'pane-1')?.target, 'w1:t1:p1');
	assert.equal(resolvePaneTarget(doc, '1:5:6')?.seat_id, 'pane-6');

	assert.equal(resolvePaneTarget(doc, 'w9:t9:p9'), null);
});
