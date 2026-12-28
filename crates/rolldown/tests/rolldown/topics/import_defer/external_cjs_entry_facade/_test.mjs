import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import path from 'node:path';

const require = createRequire(import.meta.url);
const main = require('./dist/main.js');
const other = require('./dist/other.js');

assert.strictEqual(other.ns.default, path);
assert.strictEqual(main.eagerNamespace, other.ns);
assert.strictEqual(main.lazyNamespace(), other.ns);
