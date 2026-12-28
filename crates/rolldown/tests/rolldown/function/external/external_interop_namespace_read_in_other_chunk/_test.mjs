import assert from 'node:assert/strict';
import external from 'external';

// The CommonJS and the ES module outputs give the same values.
const load = async (name) => {
  const ns = await import(`./dist/${name}.js`);
  return ns.default ?? ns;
};

assert.strictEqual((await load('main')).something, 'something');
const { external_ns } = await load('lib');
assert.strictEqual(external_ns.something, 'something');
assert.strictEqual(external_ns.default, external);
