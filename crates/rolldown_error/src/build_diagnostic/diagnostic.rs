use std::{
  fmt::{self, Display, Write as _},
  ops::Range,
  sync::OnceLock,
};

use arcstr::ArcStr;
use ariadne::{Cache, Config, Label, Report, ReportBuilder, ReportKind, Source, Span, sources};
use rustc_hash::FxHashMap;

use crate::utils::{ByteLocator, is_context_too_long};

use super::Severity;

#[derive(Debug, Clone, PartialEq, PartialOrd, Hash, Eq)]
pub struct DiagnosticFileId(ArcStr);

impl Display for DiagnosticFileId {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    self.0.fmt(f)
  }
}

impl From<ArcStr> for DiagnosticFileId {
  fn from(value: ArcStr) -> Self {
    Self(value)
  }
}

#[derive(Debug, Clone)]
pub struct RolldownLabelSpan(DiagnosticFileId, Range<usize>);

/// Diagnostics reach users through stderr (rolldown CLI and Vite print errors and warnings there).
pub fn stderr_supports_color() -> bool {
  supports_color::on_cached(supports_color::Stream::Stderr).is_some()
}

impl ariadne::Span for RolldownLabelSpan {
  type SourceId = DiagnosticFileId;

  fn source(&self) -> &Self::SourceId {
    &self.0
  }

  fn start(&self) -> usize {
    self.1.start
  }

  fn end(&self) -> usize {
    self.1.end
  }
}

#[derive(Debug, Clone)]
pub struct Diagnostic {
  pub(crate) kind: String,
  pub(crate) title: String,
  pub(crate) files: FxHashMap</* filename */ DiagnosticFileId, /* file content */ ArcStr>,
  pub(crate) labels: Vec<Label<RolldownLabelSpan>>,
  pub(crate) helps: Vec<String>,
  pub(crate) note: Option<String>,
  pub(crate) severity: Severity,
}

type AriadneReportBuilder = ReportBuilder<'static, RolldownLabelSpan>;
type AriadneReport = Report<'static, RolldownLabelSpan>;

impl Diagnostic {
  pub(crate) fn new(kind: String, summary: String, severity: Severity) -> Self {
    Self {
      kind,
      title: summary,
      files: FxHashMap::default(),
      labels: Vec::default(),
      helps: Vec::default(),
      note: None,
      severity,
    }
  }

  pub(crate) fn add_file(
    &mut self,
    filename: impl Into<ArcStr>,
    content: impl Into<ArcStr>,
  ) -> DiagnosticFileId {
    let filename = DiagnosticFileId::from(filename.into());
    self.files.entry(filename.clone()).or_insert_with(|| content.into());
    filename
  }

  #[inline]
  pub(crate) fn add_help(&mut self, message: String) -> &mut Self {
    self.helps.push(message);
    self
  }

  #[inline]
  pub(crate) fn add_note(&mut self, message: String) -> &mut Self {
    self.note = Some(message);
    self
  }

  pub(crate) fn add_label(
    &mut self,
    file_id: &DiagnosticFileId,
    range: impl Into<Range<u32>>,
    message: String,
  ) -> &mut Self {
    let range = range.into();
    let range = range.start as usize..range.end as usize;
    let label =
      Label::new(RolldownLabelSpan(file_id.0.clone().into(), range)).with_message(message);
    self.labels.push(label);
    self
  }

  fn init_report_builder(&self) -> AriadneReportBuilder {
    let mut message = self.title.clone();
    let mut builder = AriadneReport::build(
      match self.severity {
        Severity::Info => ReportKind::Advice,
        Severity::Error => ReportKind::Error,
        Severity::Warning => ReportKind::Warning,
      },
      RolldownLabelSpan(ArcStr::default().into(), 0..0),
    )
    .with_code(self.kind.clone());

    for label in self.labels.clone() {
      if is_context_too_long(&label, &self.files) {
        let span = label.span();
        let _ = write!(
          message,
          "\n - {} in {} at {:?}",
          label.display_info().msg().unwrap_or_default(),
          span.source(),
          span.start()..span.end()
        );
      } else {
        builder = builder.with_label(label);
      }
    }

    builder.with_helps(self.helps.clone());

    if let Some(note) = &self.note {
      builder = builder.with_note(note);
    }

    builder = builder.with_message(message);

    builder
  }

  pub fn convert_to_string(&self, color: bool) -> String {
    self.convert_to_string_with_cache(color, sources(self.files.clone()))
  }

  /// Like [`Self::convert_to_string`], but renders against a caller-owned ariadne
  /// source cache so the line-indexed `Source` for each file is built once and
  /// reused across many diagnostics instead of rebuilt per render (see #9748).
  fn convert_to_string_with_cache(
    &self,
    color: bool,
    mut cache: impl Cache<DiagnosticFileId>,
  ) -> String {
    let builder = self.init_report_builder();
    let mut output = Vec::new();
    let result = builder
      .with_config(
        Config::default()
          .with_color(color)
          .with_index_type(ariadne::IndexType::Byte)
          .with_severity_prefix(false),
      )
      .finish()
      .write_for_stdout(&mut cache, &mut output);
    match result {
      Ok(()) => String::from_utf8_lossy(&output).into_owned(),
      Err(_) => format!("[{}] {}", self.kind, self.title),
    }
  }

  /// Colored only when stderr supports it, so `NO_COLOR`, `FORCE_COLOR` and piped output are respected.
  pub fn to_stderr_string(&self) -> String {
    self.convert_to_string(stderr_supports_color())
  }

  /// Get the primary location information from the first label if available
  /// Returns (file_path, line, column, utf16_position)
  pub fn get_primary_location(&self) -> Option<(String, usize, usize, usize)> {
    let first_label = self.labels.first()?;
    let span = first_label.span();
    let source = self.files.get(span.source())?;

    // A start inside a char counts that whole char, and a start past the end counts the file.
    let prefix = &source[..source.ceil_char_boundary(span.start())];
    let line_start = prefix.rfind('\n').map_or(0, |i| i + 1);
    let line = 1 + memchr::memchr_iter(b'\n', &prefix.as_bytes()[..line_start]).count(); // 1-based
    let column = simd_utf16_len::utf16_len(&prefix[line_start..]); // 0-based
    let utf16_pos = simd_utf16_len::utf16_len(&prefix[..line_start]) + column;

    let file = span.source().to_string();
    Some((file, line, column, utf16_pos))
  }

  pub fn kind(&self) -> String {
    self.kind.clone()
  }

  /// Code frame of the first label's file, at the `line` and `column` that
  /// [`Self::get_primary_location`] returns.
  pub fn frame(&self, line: usize, column: usize) -> Option<String> {
    let source = self.files.get(self.labels.first()?.span().source())?;
    let frame = render_code_frame(source, line, column);
    (!frame.is_empty()).then_some(frame)
  }
}

/// Renders many diagnostics, sharing the work per source file between all of them.
///
/// Rendering diagnostics one by one rebuilds the ariadne `Source` (its rope and
/// full line index) for the whole file on every diagnostic, so emitting N
/// diagnostics that point into the same large file is O(N^2) and can appear to
/// hang the build (#9748). Sharing the `Source` and a per-source line table
/// removes that quadratic factor — the line containing an offset is found in
/// O(log lines) per diagnostic, then its UTF-16 column is read by scanning only
/// that one line (see [`ByteLocator::locate_utf16`]).
///
/// One residual cost is outside this sharing: ariadne prints the entire labelled
/// line for every diagnostic, so a pathological input where N diagnostics all land
/// on one very long line (e.g. a minified bundle) still costs O(N * line_len)
/// inside ariadne itself — the within-line column scan is bounded by that same
/// line and is not the deciding factor. The cross-diagnostic O(N^2) blow-up that
/// actually caused the reported hang is what this removes.
///
/// Several threads can render with the same renderer. The first one that needs a
/// file indexes it.
pub struct DiagnosticRenderer {
  color: bool,
  files: FxHashMap<DiagnosticFileId, RenderedFile>,
}

struct RenderedFile {
  content: ArcStr,
  index: OnceLock<(Source<ArcStr>, ByteLocator)>,
}

impl RenderedFile {
  fn index(&self) -> &(Source<ArcStr>, ByteLocator) {
    self.index.get_or_init(|| (Source::from(self.content.clone()), ByteLocator::new(&self.content)))
  }
}

impl DiagnosticRenderer {
  /// `diagnostics` are all that [`Self::render`] will get.
  pub fn new<'a>(diagnostics: impl IntoIterator<Item = &'a Diagnostic>, color: bool) -> Self {
    let mut files = FxHashMap::default();
    for diagnostic in diagnostics {
      for (id, content) in &diagnostic.files {
        files
          .entry(id.clone())
          .or_insert_with(|| RenderedFile { content: content.clone(), index: OnceLock::new() });
      }
    }
    Self { color, files }
  }

  pub fn render(&self, diagnostic: &Diagnostic) -> RenderedDiagnostic {
    let primary_location = diagnostic.labels.first().and_then(|first_label| {
      let span = first_label.span();
      let file = self.files.get(span.source())?;
      let (_, locator) = file.index();
      let (line, column, utf16_position) = locator.locate_utf16(&file.content, span.start());
      Some(DiagnosticPrimaryLocation { line, column, utf16_position })
    });
    let message = diagnostic.convert_to_string_with_cache(self.color, self);
    RenderedDiagnostic { message, primary_location }
  }
}

impl Cache<DiagnosticFileId> for &DiagnosticRenderer {
  type Storage = ArcStr;

  fn fetch(&mut self, id: &DiagnosticFileId) -> Result<&Source<ArcStr>, impl fmt::Debug> {
    let file = self.files.get(id).ok_or_else(|| format!("Failed to fetch source '{id}'"))?;
    Ok::<_, String>(&file.index().0)
  }

  fn display<'a>(&self, id: &'a DiagnosticFileId) -> Option<impl Display + 'a> {
    Some(id)
  }
}

const LINE_TRUNCATE_LENGTH: usize = 120;
const MIN_CHARACTERS_SHOWN_AFTER_LOCATION: usize = 10;
const ELLIPSIS: &str = "...";

fn leading_tabs(value: &str) -> usize {
  value.bytes().take_while(|&byte| byte == b'\t').count()
}

// Only leading tabs are expanded, each to two spaces.
fn tabs_to_spaces(value: &str) -> String {
  let leading_tabs = leading_tabs(value);
  if leading_tabs == 0 {
    return value.to_string();
  }
  let mut expanded = "  ".repeat(leading_tabs);
  expanded.push_str(&value[leading_tabs..]);
  expanded
}

// Mirrors `getCodeFrame` in packages/rolldown/src/utils/code-frame.ts. The column and all
// lengths count UTF-16 code units, like JS strings.
fn render_code_frame(source: &str, line: usize, column: usize) -> String {
  let frame_start = line.saturating_sub(3);
  let mut lines: Vec<&str> =
    source.split('\n').skip(frame_start).take(line + 2 - frame_start).collect();
  let Some(&error_line) = lines.get(line - 1 - frame_start) else {
    return String::new();
  };
  let location_width = column + leading_tabs(error_line).min(column);
  let max_line_length = (location_width + MIN_CHARACTERS_SHOWN_AFTER_LOCATION + ELLIPSIS.len())
    .max(LINE_TRUNCATE_LENGTH);

  while lines.last().is_some_and(|last| last.trim().is_empty()) {
    lines.pop();
  }

  let digits = (frame_start + lines.len()).to_string().len();
  lines
    .iter()
    .enumerate()
    .map(|(index, source_line)| {
      let line_no = frame_start + index + 1;
      let mut displayed = tabs_to_spaces(source_line);
      if simd_utf16_len::utf16_len(&displayed) > max_line_length {
        let mut len = 0;
        let end = displayed
          .char_indices()
          .find(|(_, ch)| {
            len += ch.len_utf16();
            len > max_line_length - ELLIPSIS.len()
          })
          .map_or(displayed.len(), |(index, _)| index);
        displayed.truncate(end);
        displayed.push_str(ELLIPSIS);
      }
      if line_no == line {
        let indent = digits + 2 + location_width;
        format!("{line_no:>digits$}: {displayed}\n{:indent$}^", "")
      } else {
        format!("{line_no:>digits$}: {displayed}")
      }
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// Primary source location of a diagnostic's first label.
#[derive(Debug, Clone)]
pub struct DiagnosticPrimaryLocation {
  /// 1-based line number.
  pub line: usize,
  /// 0-based UTF-16 column within the line.
  pub column: usize,
  /// UTF-16 code-unit offset from the start of the file.
  pub utf16_position: usize,
}

/// A diagnostic rendered to its display string together with its primary location.
#[derive(Debug, Clone)]
pub struct RenderedDiagnostic {
  pub message: String,
  pub primary_location: Option<DiagnosticPrimaryLocation>,
}

impl Display for Diagnostic {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    self.convert_to_string(false).fmt(f)
  }
}

#[cfg(test)]
mod tests {
  use super::{Diagnostic, DiagnosticRenderer, Severity, render_code_frame};

  /// Char-by-char reference for [`Diagnostic::get_primary_location`]. Returns
  /// `(line, column, utf16_position)`.
  fn reference_location(source: &str, start: usize) -> (usize, usize, usize) {
    let (mut line, mut column, mut utf16_pos, mut byte_count) = (1, 0, 0, 0);
    for ch in source.chars() {
      if byte_count >= start {
        break;
      }
      if ch == '\n' {
        line += 1;
        column = 0;
      } else {
        column += ch.len_utf16();
      }
      utf16_pos += ch.len_utf16();
      byte_count += ch.len_utf8();
    }
    (line, column, utf16_pos)
  }

  #[test]
  fn get_primary_location_matches_reference() {
    for source in ["", "a\nbc\n\ndef", "café\n😀xy\nz", "\n\n日本語\n💣"] {
      // Every offset, including ones inside a char, plus out-of-range ones.
      #[expect(clippy::cast_possible_truncation)]
      for start in 0..=source.len() as u32 + 2 {
        let mut diagnostic = Diagnostic::new("TEST".into(), String::new(), Severity::Error);
        let file_id = diagnostic.add_file("test.js", source);
        diagnostic.add_label(&file_id, start..start, String::new());
        let (_, line, column, utf16_pos) = diagnostic.get_primary_location().unwrap();
        assert_eq!(
          (line, column, utf16_pos),
          reference_location(source, start as usize),
          "mismatch at start {start} of {source:?}"
        );
      }
    }
  }

  #[test]
  fn shared_renderer_matches_rendering_alone() {
    let mut diagnostics = Vec::new();
    for (file, source) in [("a.js", "a();\nb('😀');\r\nc();\n"), ("b.js", ""), ("c.js", "é = 1")]
    {
      #[expect(clippy::cast_possible_truncation)]
      for start in (0..=source.len() as u32).filter(|&i| source.is_char_boundary(i as usize)) {
        let mut diagnostic = Diagnostic::new("TEST".into(), "title".into(), Severity::Warning);
        let file_id = diagnostic.add_file(file, source);
        diagnostic.add_label(&file_id, start..start, format!("label at {start}"));
        diagnostics.push(diagnostic);
      }
    }
    diagnostics.push(Diagnostic::new("NO_FILE".into(), "title".into(), Severity::Warning));

    let renderer = DiagnosticRenderer::new(&diagnostics, false);
    for diagnostic in diagnostics.iter().rev() {
      let rendered = renderer.render(diagnostic);
      assert_eq!(rendered.message, diagnostic.convert_to_string(false));
      let location = rendered.primary_location.map(|l| (l.line, l.column, l.utf16_position));
      let alone = diagnostic.get_primary_location();
      assert_eq!(location, alone.map(|(_, line, column, utf16_pos)| (line, column, utf16_pos)));
    }
  }

  #[test]
  fn code_frame_points_at_location() {
    assert_eq!(render_code_frame("a\nbcd\nef", 2, 1), "1: a\n2: bcd\n    ^\n3: ef");
  }

  #[test]
  fn code_frame_expands_tabs_and_aligns_caret() {
    assert_eq!(render_code_frame("\tfoo", 1, 1), "1:   foo\n     ^");
  }

  #[test]
  fn code_frame_preserves_non_leading_tabs() {
    assert_eq!(render_code_frame("ab\tcd", 1, 3), "1: ab\tcd\n      ^");
  }

  #[test]
  fn code_frame_truncates_long_lines() {
    let frame = render_code_frame(&"x".repeat(200), 1, 0);
    let first_line = frame.lines().next().unwrap();
    assert_eq!(first_line, format!("1: {}...", "x".repeat(117)));
  }

  #[test]
  fn code_frame_drops_trailing_blank_lines() {
    assert_eq!(render_code_frame("a\nb\n\n \n", 2, 0), "1: a\n2: b\n   ^");
  }

  #[test]
  fn frame_returns_none_without_labels() {
    let diagnostic = Diagnostic::new("X".to_string(), "title".to_string(), Severity::Error);
    assert_eq!(diagnostic.frame(1, 0), None);
  }

  #[test]
  fn frame_caret_counts_utf16_units() {
    let mut diagnostic = Diagnostic::new("X".to_string(), "title".to_string(), Severity::Error);
    let file_id = diagnostic.add_file("test.js", "😀x");
    // Byte offset 4 is `x`, which is UTF-16 column 2.
    diagnostic.add_label(&file_id, 4..5, String::new());
    let (_, line, column, _) = diagnostic.get_primary_location().unwrap();
    assert_eq!(diagnostic.frame(line, column).as_deref(), Some("1: 😀x\n     ^"));
  }
}
