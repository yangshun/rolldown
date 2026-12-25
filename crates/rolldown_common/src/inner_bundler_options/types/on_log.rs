use std::sync::Arc;
use std::{future::Future, pin::Pin};

use derive_more::Debug;
use rolldown_error::{BuildDiagnostic, RenderedDiagnostic};

use super::log_level::LogLevel;

pub type OnLogFn = dyn Fn(LogLevel, Log) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'static>>
  + Send
  + Sync;

/// Delivers the logs in order, and none after the first one whose handler fails.
pub type OnLogsFn = dyn for<'a> Fn(
    LogLevel,
    Box<dyn Iterator<Item = Log> + Send + 'a>,
  ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>
  + Send
  + Sync;

#[derive(Clone, Debug)]
#[debug("OnLogFn::Fn(...)")]
pub struct OnLog {
  one: Arc<OnLogFn>,
  many: Option<Arc<OnLogsFn>>,
}

impl OnLog {
  pub fn new(f: Arc<OnLogFn>) -> Self {
    Self { one: f, many: None }
  }

  /// Sets a faster way to deliver many logs, for a callback whose result is slow to wait for.
  #[must_use]
  pub fn with_many(mut self, f: Arc<OnLogsFn>) -> Self {
    self.many = Some(f);
    self
  }

  /// Invokes the callback now; the returned future only waits for its result.
  pub fn call(
    &self,
    log_level: LogLevel,
    log: Log,
  ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'static>> {
    (self.one)(log_level, log)
  }

  /// Invokes the callback for each log in order. A callback that fails gets no later log, and its
  /// error is returned.
  pub async fn call_in_order(
    &self,
    log_level: LogLevel,
    logs: impl Iterator<Item = Log> + Send,
  ) -> anyhow::Result<()> {
    if let Some(many) = &self.many {
      return many(log_level, Box::new(logs)).await;
    }
    for log in logs {
      self.call(log_level, log).await?;
    }
    Ok(())
  }
}

#[derive(Debug, Default, Clone)]
pub struct LogLocation {
  /// 1-based
  pub line: u32,
  /// 0-based position in the line in UTF-16 code units
  pub column: u32,
  pub file: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct Log {
  pub message: String,
  pub id: Option<String>,
  pub code: Option<String>,
  pub exporter: Option<String>,
  pub binding: Option<String>,
  pub plugin: Option<String>,
  pub loc: Option<LogLocation>,
  pub pos: Option<u32>,
  pub ids: Option<Vec<String>>,
  /// A log of a JavaScript plugin that the persistent cache sends again when it reuses a saved
  /// result: the JSON of the object that reached `onLog`. The JavaScript side passes the parsed
  /// object to `onLog`, and ignores the other fields.
  pub js_log_json: Option<String>,
}

impl Log {
  pub fn from_rendered(warning: &BuildDiagnostic, rendered: RenderedDiagnostic) -> Self {
    LogWithoutPlugin::from_rendered(warning, rendered).into_log(warning.plugin())
  }
}

#[derive(Debug, Default)]
pub struct LogWithoutPlugin {
  pub message: String,
  pub id: Option<String>,
  pub code: Option<String>,
  pub exporter: Option<String>,
  pub binding: Option<String>,
  pub loc: Option<LogLocation>,
  pub pos: Option<u32>,
  pub ids: Option<Vec<String>>,
}

impl LogWithoutPlugin {
  pub fn from_rendered(warning: &BuildDiagnostic, rendered: RenderedDiagnostic) -> Self {
    #[expect(
      clippy::cast_possible_truncation,
      reason = "line/column/position values are unlikely to exceed u32::MAX in practical use"
    )]
    let (loc, pos) = match rendered.primary_location {
      Some(location) => (
        Some(LogLocation {
          line: location.line as u32,
          column: location.column as u32,
          // Use warning.id() since the diagnostic may only store the filename.
          file: warning.id(),
        }),
        Some(location.utf16_position as u32),
      ),
      None => (None, None),
    };

    Self {
      id: warning.id(),
      exporter: warning.exporter(),
      binding: warning.binding(),
      code: Some(warning.kind().to_string()),
      message: rendered.message,
      loc,
      pos,
      ids: warning.ids(),
    }
  }

  pub fn into_log(self, plugin_name: Option<String>) -> Log {
    Log {
      message: self.message,
      id: self.id,
      code: self.code,
      exporter: self.exporter,
      binding: self.binding,
      plugin: plugin_name,
      loc: self.loc,
      pos: self.pos,
      ids: self.ids,
      js_log_json: None,
    }
  }
}
