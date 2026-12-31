//! Filesystem lookups that never hold the UI thread. A path on a dead network share can take
//! 20 seconds to fail, so each lookup runs on its own thread: the caller waits a moment for the
//! answer, and anything slower arrives later through the event loop.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// How long the UI may wait for a lookup it just started. Local disks answer well within it, so
/// their results show up on the same frame.
pub const LOOKUP_WAIT: Duration = Duration::from_millis(30);

/// Threads that may be stuck at once. One dead share must not stop lookups elsewhere.
const MAX_IN_FLIGHT: usize = 4;
const MIN_TTL: Duration = Duration::from_secs(1);
const MAX_TTL: Duration = Duration::from_secs(60);

type Load<V> = Arc<dyn Fn(&Path) -> V + Send + Sync>;
type Wake = Arc<dyn Fn() + Send + Sync>;

struct Entry<V> {
    path: PathBuf,
    value: V,
    generation: u64,
    expires_at: Instant,
}

struct InFlight<V> {
    path: PathBuf,
    generation: u64,
    rx: Receiver<(V, Duration)>,
}

/// Small cache of `path -> V` filled by background lookups. Expired values stay readable until
/// their replacement arrives.
pub struct DiskCache<V> {
    load: Load<V>,
    wake: Wake,
    capacity: usize,
    entries: Vec<Entry<V>>,
    in_flight: Vec<InFlight<V>>,
    generation: u64,
}

impl<V: Send + 'static> DiskCache<V> {
    /// `wake` runs on the lookup thread after each result, to get [`Self::poll`] called.
    pub fn new(
        capacity: usize,
        load: impl Fn(&Path) -> V + Send + Sync + 'static,
        wake: Wake,
    ) -> Self {
        Self {
            load: Arc::new(load),
            wake,
            capacity: capacity.max(1),
            entries: Vec::new(),
            in_flight: Vec::new(),
            generation: 0,
        }
    }

    /// Returns the last known value, which may be out of date. Never touches the disk.
    pub fn get(&self, path: &Path) -> Option<&V> {
        self.entries
            .iter()
            .find(|e| e.path == path)
            .map(|e| &e.value)
    }

    /// Marks every value as out of date, after something that may have changed the disk.
    pub fn invalidate(&mut self) {
        self.generation += 1;
    }

    /// Looks `path` up again if its value is missing or out of date, waiting up to `wait` only
    /// for a lookup started by this call.
    pub fn refresh(&mut self, path: &Path, wait: Duration) {
        let now = Instant::now();
        let fresh = self
            .entries
            .iter()
            .any(|e| e.path == path && e.generation == self.generation && e.expires_at > now);
        if fresh || self.is_loading(path) || self.in_flight.len() >= MAX_IN_FLIGHT {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let (load, wake, target) = (self.load.clone(), self.wake.clone(), path.to_path_buf());
        let started = thread::Builder::new()
            .name("disk-lookup".into())
            .spawn(move || {
                let began = Instant::now();
                let value = load(&target);
                let _ = tx.send((value, began.elapsed()));
                wake();
            })
            .is_ok();
        if started {
            self.in_flight.push(InFlight {
                path: path.to_path_buf(),
                generation: self.generation,
                rx,
            });
            self.wait_for(path, wait);
        }
    }

    /// Waits up to `wait` for a lookup of `path` that is already running.
    pub fn wait_for(&mut self, path: &Path, wait: Duration) {
        let Some(idx) = self.in_flight.iter().position(|f| f.path == path) else {
            return;
        };
        match self.in_flight[idx].rx.recv_timeout(wait) {
            Ok(result) => self.store(idx, result),
            Err(RecvTimeoutError::Disconnected) => {
                self.in_flight.swap_remove(idx);
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }

    /// Collects finished lookups. Returns `true` if any value arrived.
    pub fn poll(&mut self) -> bool {
        let mut arrived = false;
        for idx in (0..self.in_flight.len()).rev() {
            match self.in_flight[idx].rx.try_recv() {
                Ok(result) => {
                    self.store(idx, result);
                    arrived = true;
                }
                Err(TryRecvError::Disconnected) => {
                    self.in_flight.swap_remove(idx);
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        arrived
    }

    fn is_loading(&self, path: &Path) -> bool {
        self.in_flight.iter().any(|f| f.path == path)
    }

    fn store(&mut self, in_flight_idx: usize, (value, took): (V, Duration)) {
        let InFlight {
            path, generation, ..
        } = self.in_flight.swap_remove(in_flight_idx);
        self.entries.retain(|e| e.path != path);
        if self.entries.len() >= self.capacity {
            self.entries.remove(0);
        }
        // A slow path is asked again less often, so a dead share does not keep a thread busy
        let ttl = (took * 3).clamp(MIN_TTL, MAX_TTL);
        self.entries.push(Entry {
            path,
            value,
            generation,
            expires_at: Instant::now() + ttl,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    /// Loader whose paths starting with `slow` block until the returned gate is dropped.
    fn gated_cache() -> (DiskCache<usize>, Arc<AtomicUsize>, mpsc::Sender<()>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let (gate, blocked) = mpsc::channel::<()>();
        let blocked = Mutex::new(blocked);
        let counter = calls.clone();
        let cache = DiskCache::new(
            8,
            move |path| {
                let call = counter.fetch_add(1, Ordering::SeqCst) + 1;
                if path.to_string_lossy().starts_with("slow") {
                    let _ = blocked.lock().unwrap().recv();
                }
                call
            },
            Arc::new(|| {}),
        );
        (cache, calls, gate)
    }

    fn poll_until_arrival(cache: &mut DiskCache<usize>) {
        let started = Instant::now();
        while !cache.poll() {
            assert!(started.elapsed() < Duration::from_secs(10), "no result");
            thread::sleep(Duration::from_millis(2));
        }
    }

    const PLENTY: Duration = Duration::from_secs(10);

    #[test]
    fn fast_lookup_is_ready_on_return_and_reused() {
        let (mut cache, calls, _gate) = gated_cache();
        cache.refresh(Path::new("local"), PLENTY);
        assert_eq!(cache.get(Path::new("local")), Some(&1));
        cache.refresh(Path::new("local"), PLENTY);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!cache.poll(), "a result already returned must not trigger a redraw");
    }

    #[test]
    fn slow_lookup_returns_control_and_runs_once_until_it_ends() {
        let (mut cache, calls, gate) = gated_cache();
        let slow = Path::new("slow");
        let started = Instant::now();
        cache.refresh(slow, Duration::from_millis(20));
        for _ in 0..200 {
            cache.refresh(slow, PLENTY);
            assert_eq!(cache.get(slow), None);
        }
        assert!(started.elapsed() < Duration::from_secs(5), "the caller was blocked");

        cache.refresh(Path::new("local"), PLENTY);
        assert!(cache.get(Path::new("local")).is_some(), "other paths must still work");

        drop(gate);
        poll_until_arrival(&mut cache);
        assert!(cache.get(slow).is_some());
        cache.refresh(slow, PLENTY);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn stuck_lookups_are_capped() {
        let (mut cache, _calls, gate) = gated_cache();
        for n in 0..20 {
            cache.refresh(Path::new(&format!("slow-{n}")), Duration::ZERO);
        }
        assert_eq!(cache.in_flight.len(), MAX_IN_FLIGHT);
        drop(gate);
    }

    #[test]
    fn invalidated_value_stays_readable_until_replaced() {
        let (mut cache, _calls, _gate) = gated_cache();
        let path = Path::new("local");
        cache.refresh(path, PLENTY);
        cache.invalidate();
        assert_eq!(cache.get(path), Some(&1));
        cache.refresh(path, PLENTY);
        assert_eq!(cache.get(path), Some(&2));
    }

    #[test]
    fn result_requested_before_an_invalidation_is_looked_up_again() {
        let (mut cache, calls, gate) = gated_cache();
        let slow = Path::new("slow");
        cache.refresh(slow, Duration::ZERO);
        cache.invalidate();
        drop(gate);
        poll_until_arrival(&mut cache);
        cache.refresh(slow, PLENTY);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn oldest_value_is_dropped_at_capacity() {
        let mut cache = DiskCache::new(2, |_| (), Arc::new(|| {}));
        for name in ["a", "b", "c"] {
            cache.refresh(Path::new(name), PLENTY);
        }
        assert!(cache.get(Path::new("a")).is_none());
        assert!(cache.get(Path::new("b")).is_some());
        assert!(cache.get(Path::new("c")).is_some());
    }
}
