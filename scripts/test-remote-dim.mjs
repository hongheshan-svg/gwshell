#!/usr/bin/env node
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import ts from 'typescript';

const nodeRequire = createRequire(import.meta.url);
const src = fs.readFileSync('src/components/Settings/remoteDim.ts', 'utf8');
const js = ts.transpileModule(src, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 },
}).outputText;
const m = { exports: {} };
new Function('exports', 'require', 'module', js)(m.exports, nodeRequire, m);
const { showDimRow } = m.exports;

assert.equal(showDimRow(null), false);
assert.equal(showDimRow({ supported: false, enabled: false }), false);
assert.equal(showDimRow({ supported: true, enabled: false }), true);
assert.equal(showDimRow({ supported: true, enabled: true }), true);
console.log('remote dim ok');
