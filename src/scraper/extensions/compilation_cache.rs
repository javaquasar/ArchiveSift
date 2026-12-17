use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock, Weak};

type Entry<T> = ([u8; 32], Arc<OnceLock<Result<Arc<T>, String>>>);

/// A small LRU of compilation cells. Different keys compile without the map lock;
/// concurrent requests share initialization, including errors, while the key is resident.
pub(super) struct CompilationCache<T> {
    state: Mutex<CacheState<T>>,
    capacity: usize,
}

struct CacheState<T> {
    entries: VecDeque<Entry<T>>,
    // Registry snapshots can retain compiled components beyond LRU eviction.
    live: Vec<([u8; 32], Weak<T>)>,
}

impl<T> CompilationCache<T> {
    pub const fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(CacheState {
                entries: VecDeque::new(),
                live: Vec::new(),
            }),
            capacity,
        }
    }

    pub fn get_or_compile(
        &self,
        key: [u8; 32],
        compile: impl FnOnce() -> Result<T, String>,
    ) -> Result<Arc<T>, String> {
        let cell = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(index) = state.entries.iter().position(|(cached, _)| *cached == key) {
                let entry = state.entries.remove(index).unwrap();
                let cell = Arc::clone(&entry.1);
                state.entries.push_front(entry);
                cell
            } else {
                if let Some(artifact) = state
                    .live
                    .iter()
                    .find(|(cached, _)| *cached == key)
                    .and_then(|(_, artifact)| artifact.upgrade())
                {
                    return Ok(artifact);
                }
                let cell = Arc::new(OnceLock::new());
                state.entries.push_front((key, Arc::clone(&cell)));
                while state.entries.len() > self.capacity {
                    state.entries.pop_back();
                }
                cell
            }
        };
        cell.get_or_init(|| {
            let artifact = Arc::new(compile()?);
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state
                .live
                .retain(|(cached, entry)| *cached != key && entry.strong_count() > 0);
            state.live.push((key, Arc::downgrade(&artifact)));
            Ok(artifact)
        })
        .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn concurrent_loads_share_a_compilation_without_blocking_other_keys() {
        let cache = Arc::new(CompilationCache::new(4));
        let calls = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(std::sync::Barrier::new(8));
        let threads = (0..8)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let calls = Arc::clone(&calls);
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    cache
                        .get_or_compile([1; 32], || {
                            calls.fetch_add(1, Ordering::Relaxed);
                            // Recursing on another key would deadlock if compilation held the map lock.
                            assert_eq!(*cache.get_or_compile([2; 32], || Ok(22)).unwrap(), 22);
                            Ok(11)
                        })
                        .unwrap()
                })
            })
            .collect::<Vec<_>>();
        let artifacts = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(artifacts
            .iter()
            .all(|artifact| Arc::ptr_eq(artifact, &artifacts[0])));
    }

    #[test]
    fn eviction_reuses_live_artifacts_and_recompiles_after_the_owner_releases_them() {
        let cache = CompilationCache::new(2);
        let first = cache.get_or_compile([1; 32], || Ok(1)).unwrap();
        let second = cache.get_or_compile([2; 32], || Ok(2)).unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &cache
                .get_or_compile([1; 32], || panic!("unexpected recompile"))
                .unwrap()
        ));
        cache.get_or_compile([3; 32], || Ok(3)).unwrap();
        assert_eq!(
            *second, 2,
            "an active Store/backend must outlive cache eviction"
        );
        assert!(Arc::ptr_eq(
            &second,
            &cache
                .get_or_compile([2; 32], || panic!("recompiled a live component"))
                .unwrap(),
        ));
        drop(second);
        assert_eq!(*cache.get_or_compile([2; 32], || Ok(20)).unwrap(), 20);
        assert_eq!(cache.state.lock().unwrap().entries.len(), 2);
    }

    #[test]
    fn failed_contract_checks_are_reused_until_the_binary_changes() {
        let cache = CompilationCache::<usize>::new(2);
        assert_eq!(
            cache
                .get_or_compile([1; 32], || Err("bad ABI".into()))
                .unwrap_err(),
            "bad ABI"
        );
        assert_eq!(
            cache
                .get_or_compile([1; 32], || panic!("recompiled a rejected binary"))
                .unwrap_err(),
            "bad ABI"
        );
        assert_eq!(*cache.get_or_compile([2; 32], || Ok(2)).unwrap(), 2);
    }
}
