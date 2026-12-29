use std::{
    collections::{HashMap, hash_map::RandomState},
    hash::{BuildHasher, Hash},
    sync::{Mutex, MutexGuard, PoisonError},
};

const SHARDS: usize = 16;
const ENTRIES: usize = 1 << 16;

struct Shard<K, V> {
    recent: HashMap<K, V>,
    older: HashMap<K, V>,
}

pub(crate) struct Memo<K, V> {
    shards: [Mutex<Shard<K, V>>; SHARDS],
    entries: usize,
    hasher: RandomState,
}

impl<K, V> Default for Memo<K, V> {
    fn default() -> Self {
        Self::holding(ENTRIES)
    }
}

impl<K, V> Memo<K, V> {
    pub(crate) fn holding(entries: usize) -> Self {
        Self {
            shards: std::array::from_fn(|_| {
                Mutex::new(Shard {
                    recent: HashMap::new(),
                    older: HashMap::new(),
                })
            }),
            entries: (entries / SHARDS / 2).max(1),
            hasher: RandomState::new(),
        }
    }
}

impl<K: Eq + Hash, V: Clone> Memo<K, V> {
    pub(crate) fn get_or<E>(
        &self,
        key: K,
        make: impl FnOnce() -> std::result::Result<V, E>,
    ) -> std::result::Result<V, E> {
        let shard = &self.shards[self.hasher.hash_one(&key) as usize % SHARDS];
        if let Some(held) = self.held(shard, &key) {
            return Ok(held);
        }
        let made = make()?;
        self.keep(&mut lock(shard), key, made.clone());
        Ok(made)
    }

    fn held(&self, shard: &Mutex<Shard<K, V>>, key: &K) -> Option<V> {
        let mut shard = lock(shard);
        if let Some(held) = shard.recent.get(key) {
            return Some(held.clone());
        }
        let (key, held) = shard.older.remove_entry(key)?;
        self.keep(&mut shard, key, held.clone());
        Some(held)
    }

    fn keep(&self, shard: &mut Shard<K, V>, key: K, value: V) {
        if shard.recent.len() >= self.entries {
            shard.older = std::mem::take(&mut shard.recent);
        }
        shard.recent.insert(key, value);
    }
}

fn lock<T>(shard: &Mutex<T>) -> MutexGuard<'_, T> {
    shard.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    fn entries<K, V>(memo: &Memo<K, V>) -> usize {
        memo.shards
            .iter()
            .map(|shard| {
                let shard = lock(shard);
                shard.recent.len() + shard.older.len()
            })
            .sum()
    }

    #[test]
    fn every_key_reads_as_made_and_the_memo_stays_within_its_entries() {
        let memo = Memo::holding(256);
        for round in 0..4_u64 {
            for key in 0..2_000_u64 {
                let held = memo
                    .get_or(key, || Ok::<_, Infallible>(key * 3))
                    .expect("made");
                assert_eq!(held, key * 3, "round {round}");
                assert!(entries(&memo) <= 256);
            }
        }
    }

    #[test]
    fn a_key_asked_for_again_and_again_is_made_once() {
        let memo = Memo::holding(256);
        let mut made = 0;
        for key in 1..5_000_u64 {
            memo.get_or(key, || Ok::<_, Infallible>(key)).expect("made");
            memo.get_or(0, || {
                made += 1;
                Ok::<_, Infallible>(0)
            })
            .expect("made");
        }
        assert_eq!(made, 1);
    }

    #[test]
    fn a_failed_make_is_tried_again() {
        let memo = Memo::holding(256);
        assert_eq!(memo.get_or(1, || Err("unread")), Err("unread"));
        assert_eq!(memo.get_or(1, || Ok::<_, &str>(2)), Ok(2));
    }
}
