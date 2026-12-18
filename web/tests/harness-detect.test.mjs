import test from 'node:test'
import assert from 'node:assert/strict'
import { classifyProcessCommand } from '../harness-detect.mjs'

test('classifyProcessCommand identifies all coding harnesses and shells', () => {
	assert.equal(classifyProcessCommand('codex', '/usr/local/lib/node_modules/@openai/codex/bin/codex'), 'codex')
	assert.equal(classifyProcessCommand('node', 'node /usr/local/bin/codex --model gpt'), 'codex')
	assert.equal(classifyProcessCommand('claude', 'claude'), 'claude')
	assert.equal(classifyProcessCommand('opencode', 'opencode'), 'opencode')
	assert.equal(classifyProcessCommand('grok', '/home/user/.grok/bin/grok'), 'grok')
	assert.equal(classifyProcessCommand('agy.real', '/home/user/.local/bin/agy.real'), 'agy')
	assert.equal(classifyProcessCommand('gemini', 'node /usr/bin/gemini'), 'gemini')
	assert.equal(classifyProcessCommand('sh', 'sh'), 'sh')
	assert.equal(classifyProcessCommand('bash', '/bin/bash -l'), 'sh')
	assert.equal(classifyProcessCommand('zsh', '-zsh'), 'sh')
	assert.equal(classifyProcessCommand('python3', 'python3 app.py'), null)
})
