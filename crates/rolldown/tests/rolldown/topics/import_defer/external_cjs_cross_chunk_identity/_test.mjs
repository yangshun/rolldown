import assert from 'node:assert';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);

const main = require('./dist/main.js');
const other = require('./dist/other.js');
const lazy = main.lazyNamespace();
assert.strictEqual(lazy.y, 7);
assert.strictEqual(other.c.y, 7);
const raw = require('ext-ns');
assert.strictEqual(lazy.default, raw);
assert.strictEqual(other.c.default, raw);

// `initial-group` turns `import defer` into a normal import. Then each chunk makes its own
// namespace object, as for each external without a lazy load in CommonJS output.
if (globalThis.__configName !== 'initial-group') {
  assert.strictEqual(lazy, other.c);
}
