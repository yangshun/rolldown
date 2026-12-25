/// Calls `f` on every item, sharing the items with idle threads of the rayon pool.
///
/// Unlike with rayon's parallel iterators, the calling thread runs nothing but `f` until it
/// returns. A rayon thread that waits for its parallel iterator takes over any other job of the
/// pool. When that is long, like minifying another chunk, it delays the caller by as much, and the
/// memory of both jobs is in use at the same time.
///
/// `f` must not wait for work that needs the calling thread.
pub fn share_work<T: Send>(items: &mut [T], f: impl Fn(&mut T) + Sync) {
  #[cfg(target_family = "wasm")]
  items.iter_mut().for_each(f);
  #[cfg(not(target_family = "wasm"))]
  native::share_work(items, f);
}

/// Like `share_work`, but takes the items and returns the results in the same order.
pub fn share_work_map<T: Send, R: Send>(items: Vec<T>, f: impl Fn(T) -> R + Sync) -> Vec<R> {
  let mut items: Vec<(Option<T>, Option<R>)> =
    items.into_iter().map(|item| (Some(item), None)).collect();
  share_work(&mut items, |(item, result)| *result = item.take().map(&f));
  items.into_iter().filter_map(|(_, result)| result).collect()
}

#[cfg(not(target_family = "wasm"))]
mod native {
  use std::{
    any::Any,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
      Arc, Condvar, Mutex, PoisonError,
      atomic::{AtomicUsize, Ordering},
    },
  };

  #[derive(Default)]
  struct State {
    /// Set when the caller is about to return. A helper that starts later does nothing.
    closed: bool,
    helping: usize,
    panic: Option<Box<dyn Any + Send>>,
  }

  #[derive(Default)]
  struct Shared {
    state: Mutex<State>,
    helper_done: Condvar,
  }

  /// Waits for the helpers at work, also when `f` panics in the calling thread.
  struct Close<'a>(&'a Shared);

  impl Drop for Close<'_> {
    fn drop(&mut self) {
      let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
      state.closed = true;
      while state.helping > 0 {
        state = self.0.helper_done.wait(state).unwrap_or_else(PoisonError::into_inner);
      }
    }
  }

  struct SendPtr<T>(*mut T);

  // SAFETY: The uses below say why another thread may use the pointer.
  unsafe impl<T> Send for SendPtr<T> {}
  // SAFETY: See above.
  unsafe impl<T> Sync for SendPtr<T> {}

  impl<T> SendPtr<T> {
    // A method, so that closures capture the wrapper and not only the pointer in it.
    fn get(&self) -> *mut T {
      self.0
    }
  }

  /// A closure without its type, and so without the lifetimes that `rayon::spawn` does not accept.
  struct Work {
    data: *const (),
    call: unsafe fn(*const ()),
  }

  // SAFETY: `Work::new` only takes closures that are `Sync`.
  unsafe impl Send for Work {}

  impl Work {
    fn new<F: Fn() + Sync>(work: &F) -> Self {
      Self {
        data: std::ptr::from_ref(work).cast(),
        // SAFETY: `data` points to an `F`, and `run` requires that it is still there.
        call: |data| unsafe { (*data.cast::<F>())() },
      }
    }

    /// # Safety
    /// The closure must still be there.
    unsafe fn run(self) {
      // SAFETY: Guaranteed by the caller.
      unsafe { (self.call)(self.data) }
    }
  }

  pub fn share_work<T: Send>(items: &mut [T], f: impl Fn(&mut T) + Sync) {
    let len = items.len();
    let items = SendPtr(items.as_mut_ptr());
    let next = AtomicUsize::new(0);
    let work = || {
      loop {
        let index = next.fetch_add(1, Ordering::Relaxed);
        if index >= len {
          break;
        }
        // SAFETY: `index` is in bounds, and `next` hands out every index once. `T` is `Send`.
        f(unsafe { &mut *items.get().add(index) });
      }
    };

    let shared = Arc::new(Shared::default());
    let helpers = rayon::current_num_threads().min(len).saturating_sub(1);
    {
      let _close = Close(&shared);
      for _ in 0..helpers {
        let shared = Arc::clone(&shared);
        let work = Work::new(&work);
        rayon::spawn(move || {
          {
            let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.closed {
              return;
            }
            state.helping += 1;
          }
          // SAFETY: `Close` waits until `helping` is decremented below, so `work` is still there.
          let result = catch_unwind(AssertUnwindSafe(|| unsafe { work.run() }));
          let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
          state.helping -= 1;
          if let Err(panic) = result {
            state.panic = Some(panic);
          }
          shared.helper_done.notify_one();
        });
      }
      work();
    }
    let panic = shared.state.lock().unwrap_or_else(PoisonError::into_inner).panic.take();
    if let Some(panic) = panic {
      resume_unwind(panic);
    }
  }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
  use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Barrier,
    time::Duration,
  };

  use super::{share_work, share_work_map};

  fn pool(threads: usize) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap()
  }

  #[test]
  fn visits_every_item_once() {
    for threads in [1, 4] {
      pool(threads).install(|| {
        for len in [0, 1, 3, 1000] {
          let mut items = vec![0; len];
          share_work(&mut items, |item| *item += 1);
          assert_eq!(items, vec![1; len]);
        }
      });
    }
  }

  #[test]
  fn returns_the_results_in_order() {
    pool(4).install(|| {
      let items: Vec<String> = (0..1000).map(|index| index.to_string()).collect();
      let results = share_work_map(items, |item| item.parse::<usize>().unwrap());
      assert_eq!(results, (0..1000).collect::<Vec<_>>());
    });
  }

  #[test]
  fn passes_a_panic_on() {
    pool(4).install(|| {
      let mut items = (0..100).collect::<Vec<_>>();
      let result = catch_unwind(AssertUnwindSafe(|| {
        share_work(&mut items, |item| assert_ne!(*item, 50));
      }));
      assert!(result.is_err());
    });
  }

  #[test]
  fn does_not_run_other_jobs_while_waiting() {
    pool(2).install(|| {
      let caller = std::thread::current().id();
      let (sender, receiver) = std::sync::mpsc::channel();
      let both_started = Barrier::new(2);
      share_work(&mut [sender.clone(), sender], |sender| {
        both_started.wait();
        if std::thread::current().id() == caller {
          // A job that the caller finds first if it looks for one.
          let sender = sender.clone();
          rayon::spawn(move || sender.send("other job").unwrap());
        } else {
          std::thread::sleep(Duration::from_millis(50));
          sender.send("item").unwrap();
        }
      });
      assert_eq!(receiver.recv(), Ok("item"));
    });
  }
}
