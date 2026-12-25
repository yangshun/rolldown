//! The segmented pass has to do the same as the serial pass on the whole source.

use std::fmt::Write;

use oxc::{
  allocator::Allocator,
  codegen::{CodegenOptions, CommentOptions, LegalComment},
  minifier::{CompressOptions, MinifierOptions},
  span::SourceType,
  transformer::EngineTargets,
};
use oxc_sourcemap::Token;

use super::{SegmentSize, dce_in_segments};
use crate::{EcmaCompiler, MinifyMode};

/// The code, the mappings and their names.
type Output = (String, Vec<Token>, Vec<String>);

fn minify_options() -> MinifierOptions {
  MinifierOptions {
    mangle: None,
    mangle_properties: None,
    compress: Some(CompressOptions {
      target: EngineTargets::from_target("es2015").unwrap(),
      ..CompressOptions::dce()
    }),
  }
}

fn codegen_options() -> CodegenOptions {
  CodegenOptions {
    comments: CommentOptions {
      normal: true,
      jsdoc: true,
      annotation: true,
      legal: LegalComment::Inline,
    },
    ..CodegenOptions::default()
  }
}

fn to_output(code: String, map: Option<oxc_sourcemap::SourceMap<'_>>) -> Output {
  let map = map.unwrap();
  let names = map.get_names().map(ToString::to_string).collect();
  let tokens = map.get_tokens().map(|token| {
    let (line, column) = (token.get_dst_line(), token.get_dst_col());
    let (source_line, source_column) = (token.get_src_line(), token.get_src_col());
    Token::new(line, column, source_line, source_column, None, token.get_name_id())
  });
  (code, tokens.collect(), names)
}

fn serial(source: &str, source_type: SourceType) -> Output {
  let allocator = Allocator::default();
  let (code, map, _) = EcmaCompiler::dce_or_minify(
    &allocator,
    source,
    source_type,
    true,
    "chunk.js",
    MinifyMode::Dce,
    minify_options(),
    codegen_options(),
  )
  .unwrap();
  to_output(code, map)
}

fn segmented(source: &str, source_type: SourceType, segment_size: usize) -> Option<Output> {
  let (minify, codegen) = (minify_options(), codegen_options());
  let segment_size = SegmentSize { ideal: segment_size, max: usize::MAX };
  dce_in_segments(source, source_type, &minify, &codegen, true, segment_size)
    .map(|(code, map)| to_output(code, map))
}

/// Compares both passes and returns the code. The smallest segment size cuts the source wherever
/// it is possible, and the others leave out some of the cuts.
#[track_caller]
fn check(source: &str, source_type: SourceType) -> String {
  let expected = serial(source, source_type);
  let smallest = segmented(source, source_type, 1).expect("the source can be cut");
  assert_eq!(smallest.0, expected.0);
  assert_eq!(smallest, expected);
  for segment_size in [30, 60, 120, 240] {
    if let Some(output) = segmented(source, source_type, segment_size) {
      assert_eq!(output, expected, "segment size {segment_size}");
    }
  }
  expected.0
}

#[track_caller]
fn check_esm(source: &str) -> String {
  check(source, SourceType::mjs())
}

#[test]
fn keeps_what_other_segments_use() {
  let code = check_esm(
    r"
// a.js
var used = [];
var unused = [];
function first() { return used; }
function second() { return first(); }
function third() { return unused; }

// b.js
class A { static run() { return second(); } }
const b = A.run();
let c = 0;
function increase() { c++; }
export { b, c, increase };
",
  );
  assert!(!code.contains("unused") && !code.contains("third"), "{code}");
}

#[test]
fn removes_code_that_only_dead_code_in_other_segments_uses() {
  let code = check_esm(
    r"
// a.js
function a() { return 1; }

// b.js
function b() { return a(); }

// c.js
function c() { return b(); }

// d.js
if (false) c();
const d = globalThis.d;
if (d) console.log(d);
",
  );
  assert!(!code.contains("function"), "{code}");
}

#[test]
fn knows_pure_functions_of_other_segments() {
  let code = check_esm(
    r"
// a.js
function noop() {}
function pure(a, b = 1) { return a + b; }
var arrow = () => {};
const expression = function (a) { return { a }; };
let sequence = (0, () => {});
function impure() { console.log(1); }
function destructured({ a }) {}
async function asynchronous() {}

// b.js
noop(), pure(1), arrow(), expression(2), sequence();
impure();
destructured();
asynchronous();
const value = noop() || pure(console.log(3));
console.log(value);
new noop();
if (0) noop();
",
  );
  assert!(!code.contains("arrow") && !code.contains("sequence"), "{code}");
}

#[test]
fn knows_annotated_functions_of_other_segments() {
  let code = check_esm(
    r"
// a.js
/* @__NO_SIDE_EFFECTS__ */
function create() { return window.create(); }
/* @__NO_SIDE_EFFECTS__ */
let reassigned = function () { return window.create(); };

// b.js
const unused = create();
var alsoUnused = new create();
create();
const kept = reassigned();
function reassign() { reassigned = () => {}; }

// c.js
const used = create();
console.log(used, reassign);
if (0) create();
",
  );
  assert!(!code.contains("nused"), "{code}");
}

#[test]
fn does_not_trust_functions_that_other_segments_replace() {
  let code = check_esm(
    r"
// a.js
var hook = () => {};
function declared() {}

// b.js
hook = () => console.log(1);
declared = () => console.log(2);

// c.js
hook();
declared();
if (0) hook();
",
  );
  assert!(code.contains("hook();\ndeclared();"), "{code}");
}

#[test]
fn knows_constants_of_other_segments() {
  let code = check_esm(
    r#"
// a.js
const DEV = false;
var ZERO = 0;
const minusOne = -1;
let nothing = null;
var isUndefined = void 0;
const yes = !0;
const text = "text";
const reassignedLater = window.x;
let written = false;

// b.js
if (DEV) console.log("dev");
function later() {
  if (ZERO) console.log("zero");
  if (nothing) console.log("nothing");
  if (isUndefined) console.log("undefined");
  if (written) console.log("written");
  if (minusOne) console.log("minus one");
  return yes ? text : reassignedLater;
}
function write() { written = true; }

// c.js
console.log(later, write, typeof text === "string", minusOne < 0);
if (yes) console.log("yes");
"#,
  );
  assert!(!code.contains("\"dev\"") && code.contains("\"written\""), "{code}");
}

#[test]
fn knows_bigints_of_other_segments() {
  let code = check_esm(
    r#"
// a.js
const big = 1n;
const negative = -2n;
const number = 1;

// b.js
Math.abs(big);
Math.abs(negative);
Math.abs(number);
if (big === 1n) console.log("equal");

// c.js
console.log(big, big, -negative);
"#,
  );
  assert!(code.contains("Math.abs(big)") && !code.contains("Math.abs(number)"), "{code}");
}

/// The minifier only uses the value of a long string if the variable is read once. It doesn't use
/// the value of an exported `var` at the top level.
#[test]
fn knows_how_constants_are_used_in_other_segments() {
  let code = check_esm(
    r#"
// a.js
var once = "a long string";
var twice = "another long string";
var first = true;

// b.js
var second = 42;
if (once !== "a long string") console.log("once");
if (twice !== "another long string") console.log("twice");

// c.js
function read() { return second === 42; }
if (first) console.log("first", twice);
if (second === 42) console.log("second", read());
if (0) console.log(1);
export { first, second };
"#,
  );
  assert!(!code.contains("once") && code.contains("\"twice\""), "{code}");
  assert!(code.contains("if (first)") && code.contains("if (second"), "{code}");
}

#[test]
fn knows_variables_without_a_value() {
  let code = check_esm(
    r#"
// a.js
var early;
let later;
let assigned;

// b.js
if (early) console.log("early");
if (later) console.log("later");
console.log(typeof early === "undefined", assigned);

// c.js
assigned = window.assigned;
if (0) console.log(1);
"#,
  );
  assert!(!code.contains("early") && !code.contains("later"), "{code}");
}

#[test]
fn removes_assignments_that_nothing_reads() {
  let code = check_esm(
    r"
// a.js
let unused;
let used;
var onlyAssigned = window.first;
let { destructured } = window;

// b.js
unused = window.second;
used = window.third;
onlyAssigned = 2;

// c.js
function write() { unused = 1; }
console.log(write, used);
if (0) console.log(1);

// d.js
destructured = window.fourth;
",
  );
  assert!(!code.contains("unused") && !code.contains("onlyAssigned"), "{code}");
  // The minifier only looks at declarations of a single variable.
  assert!(code.contains("destructured = "), "{code}");
}

#[test]
fn removes_functions_of_different_segments_that_only_use_each_other() {
  let code = check_esm(
    r"
// a.js
function a() { return b(); }

// b.js
function b() { return c() + a(); }

// c.js
function c() { return [a, unusedConstant]; }
const unusedConstant = () => window.constant;

// d.js
function d() { return e(); }
function e() { return window.e; }
console.log(d());
if (0) a();
",
  );
  assert!(!code.contains("a()") && !code.contains("unusedConstant"), "{code}");
}

/// The minifier only finds such cycles between function declarations.
#[test]
fn keeps_other_declarations_that_use_each_other() {
  let code = check_esm(
    r"
// a.js
const first = () => second();
class Self { static create() { return new Self(); } }

// b.js
function second() { return first(); }

// c.js
class Used { create() { return Used; } }
console.log(1);

// d.js
if (0) console.log(Used);
",
  );
  assert!(code.contains("first") && code.contains("second") && code.contains("Self"), "{code}");
}

/// A long chain of dead code takes as many passes over the segments as over the whole chunk.
#[test]
fn removes_long_chains() {
  let mut source = String::from("\n// 0.js\nfunction f0() { return window.f; }\n");
  for index in 1..40 {
    let previous = index - 1;
    write!(
      source,
      "\n// {index}.js\nfunction f{index}() {{ v{index} = f{previous}; return f{previous}(); }}\n\
       var v{index};\n"
    )
    .unwrap();
  }
  source += "\n// end.js\nif (0) f39();\nconsole.log(1);\n";
  assert_eq!(check_esm(&source), "console.log(1);\n");
}

#[test]
fn removes_assignments_in_functions_of_other_segments() {
  let code = check_esm(
    r"
// a.js
var unread, read, merged;
merged = window.merged;
function init_a() { unread = {}; read = {}; }

// b.js
var alsoUnread;
function init_b() { init_a(); alsoUnread = [unread = 1]; }

// c.js
init_b();
function dead() { return [unread, alsoUnread]; }
if (0) dead();
console.log(read, merged);
",
  );
  assert!(!code.contains("nread") && code.contains("read = {}"), "{code}");
}

/// A function that is never called assigns to the variables.
#[test]
fn knows_variables_that_only_dead_code_assigns_to() {
  let code = check_esm(
    r#"
// a.js
let isEnabled = false;
let isChanged = false;

// b.js
function enable() { isEnabled = true; }
function change() { isChanged = true; }

// c.js
if (isEnabled) console.log("enabled");
if (isChanged) console.log("changed");
if (0) enable();
console.log(change);
"#,
  );
  assert!(!code.contains("nabled") && code.contains("\"changed\""), "{code}");
}

/// Every segment only learns about the one before it when that one has lost its dead code.
#[test]
fn uses_facts_that_are_only_known_without_dead_code() {
  let code = check_esm(
    r#"
// a.js
const DEV = false;
function warn(message) { if (DEV) console.warn(message); }

// b.js
warn("b");
function assert(value) { warn(value); }

// c.js
function describe(value) { if (DEV) return value; }
assert(1);

// d.js
const unused = describe(2);
console.log("kept");
if (0) console.log(3);
"#,
  );
  assert_eq!(code, "console.log(\"kept\");\n");
}

#[test]
fn does_not_use_a_variable_before_it_is_initialized() {
  check_esm(
    r#"
// a.js
console.log(read(), early);

// b.js
var early = true;
var late = 1;

// c.js
function read() { return early ? late : "not initialized"; }
if (0) read();
console.log(read(), early ? 1 : 2);
"#,
  );
}

#[test]
fn does_not_call_a_function_before_it_is_assigned() {
  let code = check_esm(
    r"
// a.js
const errors = [];
try {
  run();
} catch (error) {
  errors.push(error.name);
}

// b.js
var run = () => {};
console.log(errors, run);
",
  );
  assert!(code.contains("try"), "{code}");
}

#[test]
fn keeps_assignments_that_other_segments_can_see() {
  let code = check_esm(
    r#"
// a.js
let state;
let log = [];
function noop() {}
const object = {};

// b.js
state = 1;
noop.displayName = "noop";
object.property = 1;
log.push(state = 2);

// c.js
state = 3;
function read() { return [state, noop, object]; }
read.property = 1;

// d.js
console.log(read(), log);
if (0) read();
"#,
  );
  assert!(code.contains("noop.displayName"), "{code}");
}

#[test]
fn destructuring_assignments_are_writes() {
  check_esm(
    r#"
// a.js
let first = false, second = false, third = false;

// b.js
[first, { second }] = window.values;
for (third of window.others) console.log(1);

// c.js
if (first) console.log("first");
if (second) console.log("second");
if (third) console.log("third");
if (0) console.log("never");
"#,
  );
}

#[test]
fn merges_imports_and_exports() {
  let code = check_esm(
    r#"import { a, unused } from "a";
import { b } from "a";
import * as c from "c";
import "d";
import { onlyExported } from "e";

// a.js
function used() { return a + b; }
const local = used();

// b.js
if (false) console.log(c);
console.log(local);
export { a, local, onlyExported, used as default };
"#,
  );
  assert!(code.contains("import { a, b } from \"a\";\nimport \"c\";"), "{code}");

  let code = check_esm(
    r#"import { a } from "a";
import { b, c } from "b";

// a.js
function used() { return b; }
console.log(used());

// b.js
if (false) console.log(a, c);
export { a };
"#,
  );
  assert!(code.contains("import { b } from \"b\";"), "{code}");
  assert!(code.contains("export { a } from \"a\";"), "{code}");
}

#[test]
fn keeps_the_text_after_the_exports() {
  check_esm(
    r#"#!/usr/bin/env node
/* banner */
"use client";

// a.js
const a = 1;
function b() { return a; }
export { a, b };
b();
/* footer */
console.log(a);
"#,
  );
}

#[test]
fn default_export_at_the_end() {
  for end in [
    "export default require_a();\n",
    "export default require_a();\n/* footer */\n",
    "export default require_a();\nexport { b, require_a as \"module.exports\" };\n",
    "export { b };\nexport default require_a();\n",
  ] {
    let code = check_esm(&format!(
      "\n// a.js\nvar require_a = () => window.a;\nfunction unused() {{}}\n\n// b.js\nconst b = \
       window.b;\nconsole.log(b);\n\n// c.js\nif (0) unused();\nconsole.log(3);\n{end}"
    ));
    assert!(code.contains("export default require_a();") && !code.contains("unused"), "{code}");
  }
  // Something else is between the exports, so only the last one is at the end.
  check_esm(
    "\n// a.js\nconst a = window.a;\n\n// b.js\nconsole.log(2);\nconsole.log(a);\nexport { a };\n",
  );
}

/// The code after the exports belongs to the first segment, but it runs last.
#[test]
fn declarations_after_the_exports_are_not_shared() {
  let source = |declaration: &str, usage: &str| {
    format!(
      "\n// a.js\nconst a = window.a;\n{usage}\n\n// b.js\nconst b = 0;\nconsole.log(b);\n\nexport \
       {{ a }};\n{declaration}\nconsole.log(a, b);\n"
    )
  };
  check_esm(&source("function late() { return b; }", "console.log(1);"));
  check_esm(&source("var late = 1;", "console.log(1);"));
  let is_cut = |source: String| segmented(&source, SourceType::mjs(), 1).is_some();
  assert!(!is_cut(source("function late() { return b; }", "}\n{ console.log(late()); }\n{")));
  assert!(!is_cut("\n// a.js\nconst a = window.a;\n\n// b.js\nconsole.log(late());\n\nexport { a };\nfunction late() { return 1; }\n".to_string()));
  assert!(!is_cut("\n// a.js\nconst a = window.a;\n\n// b.js\nif (late) console.log(1);\n\nexport { a };\nvar late = 1;\n".to_string()));
}

#[test]
fn export_in_a_template_literal_is_not_the_end() {
  check_esm(
    r"
// a.js
const template = `
export default 1;

// b.js
export { c };
`;

// c.js
const c = () => template;
console.log(c());
",
  );
}

#[test]
fn moves_cuts_out_of_statements() {
  check_esm(
    r"
// a.js
const code = `
function notCode() {}

// b.js
var alsoNotCode;
`;
/*
function comment() {}

// c.js
var c;
*/
function f() {
  return `
function g() {}
`;
}

// d.js
const d = [f, code, code]
var e = d
var [first] = e

// e.js
;(function () { console.log(first); })()
console.log(d);
if (0) console.log(1);

// f.js
function g(value) { return typeof value === 'function' ? value() : value; }
function h(value) { console.log(g(value), g(d), g(e), g(first), g(code)); }

// g.js
h('a statement that is longer than this source would have to be cut for nothing');
h('so there has to be some more text');
",
  );
}

#[test]
fn moves_cuts_out_of_chains_of_variables() {
  let code = check_esm(
    r"
// a.js
var a_default = window.a;

// b.js
var b_default = window.b;
function between() { return window.between; }

// c.js
var c_default = { a: a_default, b: b_default };

// d.js
var d = [c_default], e = [d];
console.log(e, between());

// e.js
const kept = window.kept;
console.log(1);

// f.js
console.log(kept);
if (0) console.log(2);
",
  );
  assert!(!code.contains("_default") && code.contains("kept"), "{code}");
}

#[test]
fn shadowed_names_are_not_shared() {
  check_esm(
    r"
// a.js
const name = false;
function value() { return 1; }

// b.js
function b(name) { const value = () => name(); value(); return name ? 1 : 2; }

// c.js
console.log(b(() => 3), function name() { return name; });
{ let value = () => console.log(4); value(); }
if (0) console.log(value);
",
  );
}

#[test]
fn keeps_comments() {
  let code = check_esm(
    r"/*! legal banner */
// a.js
/**
 * Documentation
 * @license
 */
function a() { /* c8 ignore next */ return /* inner */ 1; }

// b.js
/* v8 ignore file */
/* @preserve */
const b = /* @__PURE__ */ a();
/* istanbul ignore next */
const c = /* #__PURE__ */ a();
console.log(c, c);

// c.js
/* istanbul ignore file */
console.log(/* webpackIgnore: true */ b);
/* before the end */
",
  );
  assert!(code.contains("v8 ignore file") && code.contains("istanbul ignore file"), "{code}");
}

/// A legal comment of removed code can be the last text of a segment, without a line break after
/// it. Then the output of the next segment starts in the same line.
#[test]
fn legal_comments_on_the_line_of_the_next_segment() {
  let code = check_esm(
    r"
// a.js
console.log(1);
/*! first */ function a() { return 1; }
/*! second 😀 */ function b() { return a(); }
function used(value) { return value; }

// b.js
function c() { return b(); }
console.log(used(2), used(3));
if (0) c();
/*! third */ function d() { return 1; }
export { used };
",
  );
  assert!(code.contains("\n/*! second 😀 */ function used"), "{code}");
  assert!(code.contains("/*! third */ export { used }"), "{code}");
}

#[test]
fn coverage_comments_that_are_not_at_the_start() {
  check_esm(
    r"
// a.js
console.log(1);

// b.js
console.log(2);
/* v8 ignore file */
console.log(3);

// c.js
function c() { /* istanbul ignore file */ return 1; }
if (0) c();
console.log(4);
",
  );
}

#[test]
fn legal_comments_outlive_their_code() {
  let code = check_esm(
    r"
// a.js
function a() {
  /*! a, inner */
  return 1;
}
console.log(1);

// b.js
/*! b */
const b = 1;
function c() {
  /* removed */
  //! c, inner
}

// d.js
/*! d */
if (false) c();
console.log(2);
export {};
",
  );
  for comment in ["a, inner", "! b", "c, inner", "! d"] {
    assert!(code.contains(comment), "{comment}: {code}");
  }
  assert!(!code.contains("removed"), "{code}");
}

#[test]
fn comments_at_the_end() {
  for last in ["b();", "if (0) b();"] {
    for comment in ["// end", "/* end */", "/*! end */", "/** end */\n// end", "//# sourceURL=a"] {
      for separator in ["\n", " "] {
        check_esm(&format!(
          "// a.js\nconsole.log(1);\n\n// b.js\nfunction b() {{ c(); }}\n{last}{separator}{comment}\n"
        ));
      }
    }
  }
}

#[test]
fn comments_stay_with_their_statement() {
  let code = check_esm(
    r#"
// a.js
console.log("a");

// b.json with { type: "json" }
var b = { "key": true };
// c.js
console.log(b);
function c() { c(); }
console.log(c);
"#,
  );
  assert!(!code.contains("json"), "{code}");
}

#[test]
fn direct_eval_can_use_every_binding() {
  let code = check_esm(
    r#"import { a } from "a";

// a.js
const constant = false;
function unused() {}
var single = window.single;

// b.js
console.log(single);
function run(code) { const local = 1; return eval(code); }

// c.js
if (constant) console.log(1);
unused();
console.log(run("unused()"));
if (0) console.log(2);
export { a };
"#,
  );
  assert!(code.contains("function unused"), "{code}");
}

/// Without the `eval`, the minifier could do more in the other segments.
#[test]
fn direct_eval_in_dead_code() {
  let source = "\n// a.js\nfunction a(code) { return eval(code); }\nfunction unused() {}\n\n// \
                b.js\nfunction b() {}\nconsole.log(1);\n";
  assert_eq!(segmented(source, SourceType::mjs(), 1), None);
  assert_eq!(serial(source, SourceType::mjs()).0, "console.log(1);\n");
}

#[test]
fn commonjs_with_and_without_strict_mode() {
  for directive in ["", "\"use strict\";\n", "/* banner */\n'use strict';\n\"use client\";\n"] {
    let source = format!(
      r#"{directive}Object.defineProperty(exports, Symbol.toStringTag, {{ value: "Module" }});
let external = require("external");

// a.js
function a() {{ return this; }}
var yes = !0;
const unused = 1;

// b.js
var b = a();
if (yes) b = external.b;
"use strict";

// c.js
(function () {{ console.log(b); }})();
if (0) a();
exports.a = a;
exports.b = b;
"#
    );
    check(&source, SourceType::cjs());
  }
}

#[test]
fn directives_stay_at_the_start() {
  // The first cut is between the directives.
  let source =
    "\"use client\";\n\n// a.js\n\"use strict\";\nconsole.log(1);\n\n// b.js\nconsole.log(2);\n";
  let code = check_esm(source);
  assert!(code.starts_with("\"use client\";\n// a.js\n\"use strict\";\n"), "{code}");
  // Every segment has to know whether the chunk is strict.
  assert_eq!(segmented(source, SourceType::cjs(), 1), None);
}

#[test]
fn line_terminators_in_literals() {
  check_esm(
    "\n// a.js\nconst a = `\r\n\r \u{2028}é\u{2029}`;\nconsole.log(a, \"\u{2028}\", a);\r\n\n// \
     b.js\r\nconst b = \"😀\"; console.log(b, b);\r\nfunction renamed() {}\n\n// c.js\nconsole.\
     log(renamed);\r\nif (0) a;\n",
  );
}

#[test]
fn other_statements() {
  check_esm(
    r#"
// a.js
label: for (const x of window.xs) { if (x) break label; else continue label; }
try { console.log(1); } catch { console.log(2); } finally { console.log(3); }

// b.js
switch (window.y) { case 1: console.log(4); break; default: }
do { console.log(5); } while (window.z);
class B extends window.C { #private = 1; static { console.log(this); } get x() { return this.#private; } }

// c.js
const lazy = await import("lazy");
using resource = window.resource;
for (var i = 0, n = 3; i < n; i++) console.log(i, B, lazy);
if (window.a) console.log(6); else if (0) console.log(7);
while (0) console.log(8);
"#,
  );
}

#[test]
fn unsupported_sources() {
  let options = |source: &str, source_type| segmented(source, source_type, 1).is_some();
  let source = "var a = 1;\nvar b = a;\nconsole.log(a, b);\n";
  assert!(options(source, SourceType::mjs()));
  assert!(options(source, SourceType::cjs()));
  // The variables of a script are visible to other scripts.
  assert!(!options(source, SourceType::script()));
  // There is nothing to cut.
  assert!(!options("", SourceType::mjs()));
  assert!(!options("console.log(1);\n", SourceType::mjs()));
  assert!(!options("(function () {\n\tvar a = 1;\n\treturn a;\n})();\n", SourceType::mjs()));
  // The names are used for the markers.
  assert!(!options("var a = 1;\nvar __rolldown_dce_keep__ = a;\n", SourceType::mjs()));
  for marker in ["__rolldown_dce_barrier__", "__rolldown_dce_\\u0062arrier__"] {
    let source = format!("var a = 1;\nconsole.log(a);\n{marker}();\nconsole.log(2);\n");
    assert!(!options(&source, SourceType::mjs()), "{source}");
    let source = format!("var a = {{\n{marker}() {{}}\n}};\nconsole.log(a);\nconsole.log(2);\n");
    assert!(!options(&source, SourceType::mjs()), "{source}");
  }
  // The minifier writes `0 / 0` as `NaN`, which is wrong if there is a binding with this name.
  assert!(!options("var NaN = 1;\nconsole.log(0 / 0);\nconsole.log(NaN);\n", SourceType::cjs()));
  // Two declarations of a variable in different segments.
  assert!(!options("var a = 1;\nvar a = 2;\nconsole.log(a);\n", SourceType::mjs()));
  // The serial pass reports the errors.
  assert!(!options("var a = 1;\nvar b = ;\nvar c = 1;\n", SourceType::mjs()));
  // Only the first segment can have imports and exports.
  assert!(!options("var a = 1;\nvar b = 1;\nimport 'c';\nvar d;\n", SourceType::mjs()));
}

/// With one large segment there is nothing to do for the other threads.
#[test]
fn large_segments() {
  let minify = minify_options();
  let codegen = codegen_options();
  let is_cut = |source: &str| {
    let size = SegmentSize { ideal: 64, max: source.len() / 2 };
    dce_in_segments(source, SourceType::mjs(), &minify, &codegen, false, size).is_some()
  };
  let lines = |count| {
    (0..count)
      .fold(String::new(), |lines, i| format!("{lines}var a{i} = window.a; log(a{i}, a{i});\n"))
  };
  assert!(is_cut(&lines(20)));
  let function = format!("function f() {{\n{}}}\nlog(f, f);\n", lines(20).replace("var", "\tvar"));
  assert!(!is_cut(&format!("{}{function}", lines(10))));
  assert!(is_cut(&format!("{function}{}", lines(30))));
  // This is only known after the parts of the template literal were joined.
  let template = format!("const b = `\n{}`;\nlog(b, b);\n", lines(20));
  assert!(!is_cut(&format!("{}{template}", lines(10))));
  // The chain of variables has to stay in one segment.
  let chain = (1..30).fold(String::from("var b0 = window.b;\n"), |chain, i| {
    format!("{chain}var b{i} = [b{}];\n", i - 1)
  });
  assert!(!is_cut(&format!("{chain}log(b29);\n{}", lines(2))));
}
