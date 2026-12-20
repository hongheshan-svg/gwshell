#!/usr/bin/env node
import assert from 'node:assert/strict';
import fs from 'node:fs';
import ts from 'typescript';

const load = (file, requires = {}) => {
  const src = fs.readFileSync(file, 'utf8');
  const js = ts.transpileModule(src, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  }).outputText;
  const m = { exports: {} };
  new Function('exports', 'require', 'module', js)(m.exports, (name) => requires[name] ?? {}, m);
  return m.exports;
};

const devices = load('src/lib/remoteDesktop/devices.ts');
const { accountErrorKey, shortId } = load('src/lib/remoteDesktop/account.ts', {
  './devices': devices,
});

assert.equal(accountErrorKey('login_expired'), 'remote_account_err_expired');
assert.equal(
  accountErrorKey('login_unreachable: connection refused'),
  'remote_account_err_unreachable',
);
// Errors of the devices keep their own texts.
assert.equal(accountErrorKey('declined'), 'remote_devices_err_declined');
assert.equal(accountErrorKey('codes_differ'), 'remote_account_err_differ');
assert.equal(accountErrorKey('something else'), null);
assert.equal(shortId('0123456789abcdef0123'), '0123 4567 89ab cdef');
console.log('remote account helpers ok');
