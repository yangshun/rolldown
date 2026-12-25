mod normalize_binding_transform_options;

pub mod collapse_sourcemaps;
pub mod create_bundler_config_from_binding_options;
pub mod minify_options_conversion;
pub mod napi_error;
pub mod normalize_binding_options;

use std::any::Any;
use std::{future::Future, pin::Pin};

use napi::{
  Env,
  bindgen_prelude::{PromiseRaw, ToNapiValue},
};
use napi_derive::napi;
use rolldown_tracing::try_init_tracing;

pub use normalize_binding_transform_options::normalize_binding_transform_options;

/// Spawn the future of an async binding method and return its promise.
///
/// Boxing gives every async body one tokio task harness per output type, at one heap allocation
/// per call.
/// On wasm, the call also holds the shared runtime until its promise settles, so every async
/// binding method that spawns, including the per-hook `this.resolve()` and `this.load()`, goes
/// through here.
pub fn spawn_boxed_future<T: 'static + Send + ToNapiValue>(
  env: &Env,
  fut: impl 'static + Send + Future<Output = napi::Result<T>>,
) -> napi::Result<PromiseRaw<'_, T>> {
  let fut: Pin<Box<dyn Future<Output = napi::Result<T>> + Send>> = Box::pin(fut);
  #[cfg(all(target_family = "wasm", tokio_unstable))]
  {
    // Calls retain the runtime until their JS promise settles.
    // See internal-docs/rust-classic-bundler/implementation.md.
    crate::start_async_runtime();
    let result = napi::bindgen_prelude::execute_tokio_future_with_finalize_callback(
      env.raw(),
      fut,
      |env, value| unsafe { T::to_napi_value(env, value) },
      Some(Box::new(|_| crate::shutdown_async_runtime())),
    );
    match result {
      Ok(promise) => Ok(PromiseRaw::new(env.raw(), promise)),
      Err(error) => {
        crate::shutdown_async_runtime();
        Err(error)
      }
    }
  }
  #[cfg(not(all(target_family = "wasm", tokio_unstable)))]
  env.spawn_future(fut)
}

#[napi]
pub struct TraceSubscriberGuard {
  guard: Option<Box<dyn Any + Send>>,
}

#[napi]
impl TraceSubscriberGuard {
  #[napi]
  pub fn close(&mut self) {
    self.guard.take();
  }
}

#[napi]
pub fn init_trace_subscriber() -> Option<TraceSubscriberGuard> {
  let maybe_guard = try_init_tracing();
  let guard = maybe_guard?;
  Some(TraceSubscriberGuard { guard: Some(guard) })
}

pub fn handle_result<T>(result: anyhow::Result<T>) -> napi::Result<T> {
  result.map_err(|e| match e.downcast::<napi::Error>() {
    Ok(e) => e,
    Err(e) => napi::Error::from_reason(format!("Rolldown internal error: {e}")),
  })
}
