import { isWasiTest } from 'rolldown-tests/utils';
import { rolldown } from 'rolldown';
import { expect, test } from 'vitest';

// Regression test for https://github.com/rolldown/rolldown/issues/9748.
//
// Emitting a high volume of warnings used to be O(N^2): for every warning,
// rolldown re-scanned the source from offset 0 to locate the span and rebuilt
// the ariadne `Source` (line index) for the whole file. With tens of thousands
// of warnings in one large module that made the build appear to hang. The
// per-source `Source` / line index is now built once and shared across all
// diagnostics instead of rebuilt per warning, removing that quadratic blow-up,
// so even 20k warnings finish in well under a second. This asserts both that the
// build completes and that every warning is delivered exactly once (none dropped
// or duplicated).
test(
  'delivers every warning when a build emits a high volume of them',
  { timeout: isWasiTest ? 60_000 : 20_000 },
  async () => {
    const WARNING_COUNT = 20000;
    const virtualId = '\0many-eval-warnings';

    let evalWarnings = 0;
    const bundle = await rolldown({
      input: virtualId,
      plugins: [
        {
          name: 'virtual-eval',
          resolveId(id) {
            if (id === virtualId) return id;
          },
          load(id) {
            if (id === virtualId) {
              // Each direct `eval(...)` call emits one EVAL warning during scan.
              let src = '';
              for (let i = 0; i < WARNING_COUNT; i++) src += `eval("${i}");\n`;
              return src;
            }
          },
        },
      ],
      onwarn(warning) {
        if (warning.code === 'EVAL') evalWarnings++;
      },
    });
    await bundle.generate({});
    await bundle.close();

    expect(evalWarnings).toBe(WARNING_COUNT);
  },
);

// A warning handler is allowed to `throw` to abort the build, and must not be called for a later
// warning then. Rust queues the calls of many warnings at once, because waiting for each call
// before the next one costs two thread switches per warning. So by the time Rust sees the error,
// the calls for the later warnings are already queued, and the JS side has to skip them. The
// second case throws after Rust has queued calls for the second time (`MAX_QUEUED_LOGS`).
test.each([1, 1500])(
  'throwing from a warning handler at call %i aborts before invoking later handlers',
  async (throwingCall) => {
    const WARNING_COUNT = 4000;
    const virtualId = '\0throwing-eval-warnings';

    let calls = 0;
    await expect(
      (async () => {
        let bundle;
        try {
          bundle = await rolldown({
            input: virtualId,
            plugins: [
              {
                name: 'virtual-eval',
                resolveId(id) {
                  if (id === virtualId) return id;
                },
                load(id) {
                  if (id === virtualId) {
                    let src = '';
                    for (let i = 0; i < WARNING_COUNT; i++) src += `eval("${i}");\n`;
                    return src;
                  }
                },
              },
            ],
            onwarn() {
              calls++;
              if (calls === throwingCall) throw new Error('abort from warning handler');
            },
          });
          await bundle.generate({});
        } finally {
          await bundle?.close();
        }
      })(),
    ).rejects.toThrow('abort from warning handler');

    expect(calls).toBe(throwingCall);
  },
);

// Each warning is a call of its own from the native side, so what a handler queues runs before the
// handler gets the next warning.
test('runs the microtasks and ticks of a warning handler before the next warning', async () => {
  const virtualId = '\0ordered-eval-warnings';
  const events: string[] = [];
  let calls = 0;
  const bundle = await rolldown({
    input: virtualId,
    plugins: [
      {
        name: 'virtual-eval',
        resolveId(id) {
          if (id === virtualId) return id;
        },
        load(id) {
          if (id === virtualId) return 'eval("0");\neval("1");\neval("2");\n';
        },
      },
    ],
    onwarn(warning) {
      const index = calls++;
      events.push(`warning ${index} at line ${warning.loc?.line}`);
      process.nextTick(() => events.push(`tick ${index}`));
      void Promise.resolve().then(() => events.push(`microtask ${index}`));
    },
  });
  await bundle.generate({});
  await bundle.close();

  expect(events).toStrictEqual(
    [0, 1, 2].flatMap((index) => [
      `warning ${index} at line ${index + 1}`,
      `tick ${index}`,
      `microtask ${index}`,
    ]),
  );
});
