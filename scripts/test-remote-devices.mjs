#!/usr/bin/env node
import assert from 'node:assert/strict';
import fs from 'node:fs';
import ts from 'typescript';

const src = fs.readFileSync('src/lib/remoteDesktop/devices.ts', 'utf8');
const js = ts.transpileModule(src, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
}).outputText;
const m = { exports: {} };
new Function('exports', 'require', 'module', js)(m.exports, () => ({}), m);
const { isMemberHost, pairingDigits, groupPairing, pairingComplete, addedBy, deviceErrorKey } =
  m.exports;

assert.equal(isMemberHost('member:00ff'), true);
assert.equal(isMemberHost('123456789012'), false);
assert.equal(isMemberHost(undefined), false);

assert.equal(groupPairing('12345678901298765432'), '1234 5678 9012 9876 5432');
assert.equal(groupPairing('1234-5678 9012 9876 5432 999'), '1234 5678 9012 9876 5432');
assert.equal(pairingDigits('ab12 3'), '123');
assert.equal(pairingComplete('1234 5678 9012 9876 5432'), true);
assert.equal(pairingComplete('1234 5678 9012 9876 543'), false);

const device = (name, by, me = false) => ({ name, added_by: by, me, member: name });
const list = [device('a', '', true), device('b', 'a'), device('c', 'b'), device('d', 'b')];
assert.deepEqual(
  addedBy(list, 'b').map((d) => d.name),
  ['c', 'd'],
);
assert.deepEqual(addedBy(list, 'c'), []);

assert.equal(deviceErrorKey('wrong_secret'), 'remote_devices_err_wrong_secret');
assert.equal(deviceErrorKey('something else'), null);

// Every key the code can ask for exists in both languages.
for (const lang of ['en', 'zh']) {
  const keys = JSON.parse(fs.readFileSync(`src/i18n/locales/gwshell.${lang}.json`, 'utf8'));
  for (const [, key] of src.matchAll(/'(remote_[a-z_]+)'/g)) {
    assert.ok(key in keys, `${lang}: ${key}`);
  }
}
console.log('remote devices ok');
