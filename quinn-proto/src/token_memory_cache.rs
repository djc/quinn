//! Storing tokens sent from servers in NEW_TOKEN frames and using them in subsequent connections

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use bytes::Bytes;
use lru_slab::LruSlab;
use tracing::trace;

use crate::token::TokenStore;

/// `TokenStore` implementation that stores up to `N` tokens per server name for up to a
/// limited number of server names, in-memory
///
/// The per-server limit is shared across versions. Tokens are only retrieved for the version
/// they were stored with.
#[derive(Debug)]
pub struct TokenMemoryCache(Mutex<State>);

impl TokenMemoryCache {
    /// Construct empty
    pub fn new(max_server_names: u32, max_tokens_per_server: usize) -> Self {
        Self(Mutex::new(State::new(
            max_server_names,
            max_tokens_per_server,
        )))
    }
}

impl TokenStore for TokenMemoryCache {
    fn insert(&self, server_name: &str, token: Bytes) {
        self.insert_for_version(server_name, 1, token);
    }

    fn take(&self, server_name: &str) -> Option<Bytes> {
        self.take_for_version(server_name, 1)
    }

    fn insert_for_version(&self, server_name: &str, version: u32, token: Bytes) {
        trace!(%server_name, version, "storing token");
        self.0.lock().unwrap().store(server_name, version, token);
    }

    fn take_for_version(&self, server_name: &str, version: u32) -> Option<Bytes> {
        let token = self.0.lock().unwrap().take(server_name, version);
        trace!(%server_name, version, found=%token.is_some(), "taking token");
        token
    }
}

/// Defaults to a maximum of 256 servers and 2 tokens per server
impl Default for TokenMemoryCache {
    fn default() -> Self {
        Self::new(256, 2)
    }
}

/// Lockable inner state of `TokenMemoryCache`
#[derive(Debug)]
struct State {
    max_server_names: u32,
    max_tokens_per_server: usize,
    // map from server name to index in lru
    lookup: HashMap<Arc<str>, u32>,
    lru: LruSlab<CacheEntry>,
}

impl State {
    fn new(max_server_names: u32, max_tokens_per_server: usize) -> Self {
        Self {
            max_server_names,
            max_tokens_per_server,
            lookup: HashMap::new(),
            lru: LruSlab::default(),
        }
    }

    fn store(&mut self, server_name: &str, version: u32, token: Bytes) {
        if self.max_server_names == 0 || self.max_tokens_per_server == 0 {
            return;
        }

        if let Some(&slot) = self.lookup.get(server_name) {
            let tokens = &mut self.lru.get_mut(slot).tokens;
            if tokens.len() >= self.max_tokens_per_server {
                debug_assert_eq!(tokens.len(), self.max_tokens_per_server);
                tokens.pop_front();
            }
            tokens.push_back((version, token));
            return;
        }

        if self.lru.len() >= self.max_server_names {
            // A full cache with a positive capacity always has an entry to evict.
            let slot = self.lru.lru().unwrap();
            let entry = self.lru.remove(slot);
            let removed = self.lookup.remove(&entry.server_name);
            debug_assert!(removed.is_some());
        }

        let server_name = Arc::<str>::from(server_name);
        let slot = self.lru.insert(CacheEntry {
            server_name: server_name.clone(),
            tokens: VecDeque::from([(version, token)]),
        });
        self.lookup.insert(server_name, slot);
    }

    fn take(&mut self, server_name: &str, version: u32) -> Option<Bytes> {
        let slab_key = *self.lookup.get(server_name)?;
        let position = self
            .lru
            .peek(slab_key)
            .tokens
            .iter()
            .position(|(stored_version, _)| *stored_version == version)?;

        // Update recency only for a hit. The position came from the same queue above.
        let entry = self.lru.get_mut(slab_key);
        let (_, token) = entry.tokens.remove(position).unwrap();

        if entry.tokens.is_empty() {
            self.lru.remove(slab_key);
            self.lookup.remove(server_name);
        }

        Some(token)
    }
}

/// Cache entry within `TokenMemoryCache`'s LRU slab
#[derive(Debug)]
struct CacheEntry {
    server_name: Arc<str>,
    // invariant: tokens is never empty
    tokens: VecDeque<(u32, Bytes)>,
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use rand::prelude::*;
    use rand_pcg::Pcg32;

    #[test]
    fn cache_eviction_after_versioned_lookup() {
        let cache = TokenMemoryCache::new(2, 2);
        let v1_token = Bytes::from_static(b"v1");
        let v2_token = Bytes::from_static(b"v2");
        cache.insert("older", v1_token.clone());
        cache.insert_for_version("older", crate::QUIC_VERSION_2, v2_token.clone());
        cache.insert("newer", Bytes::from_static(b"other server"));

        assert_eq!(cache.take("older"), Some(v1_token));
        assert!(
            cache
                .take_for_version("newer", crate::QUIC_VERSION_2)
                .is_none()
        );
        cache.insert("replacement", Bytes::from_static(b"new server"));

        assert!(cache.take("newer").is_none());
        assert_eq!(
            cache.take_for_version("older", crate::QUIC_VERSION_2),
            Some(v2_token)
        );
    }

    fn new_rng() -> impl Rng {
        Pcg32::new(0xdeadbeefdeadbeef, 0xdeadbeefdeadbeef)
    }

    #[test]
    fn cache_test() {
        let mut rng = new_rng();
        const N: usize = 2;

        for _ in 0..10 {
            let mut cache_1: Vec<(u32, VecDeque<Bytes>)> = Vec::new(); // keep it sorted oldest to newest
            let cache_2 = TokenMemoryCache::new(20, 2);

            for i in 0..200 {
                let server_name = rng.random::<u32>() % 10;
                if rng.random_bool(0.666) {
                    // store
                    let token = Bytes::from(vec![i]);
                    println!("STORE {server_name} {token:?}");
                    if let Some((j, _)) = cache_1
                        .iter()
                        .enumerate()
                        .find(|&(_, &(server_name_2, _))| server_name_2 == server_name)
                    {
                        let (_, mut queue) = cache_1.remove(j);
                        queue.push_back(token.clone());
                        if queue.len() > N {
                            queue.pop_front();
                        }
                        cache_1.push((server_name, queue));
                    } else {
                        let mut queue = VecDeque::new();
                        queue.push_back(token.clone());
                        cache_1.push((server_name, queue));
                        if cache_1.len() > 20 {
                            cache_1.remove(0);
                        }
                    }
                    cache_2.insert(&server_name.to_string(), token);
                } else {
                    // take
                    println!("TAKE {server_name}");
                    let expecting = cache_1
                        .iter()
                        .enumerate()
                        .find(|&(_, &(server_name_2, _))| server_name_2 == server_name)
                        .map(|(j, _)| j)
                        .map(|j| {
                            let (_, mut queue) = cache_1.remove(j);
                            let token = queue.pop_front().unwrap();
                            if !queue.is_empty() {
                                cache_1.push((server_name, queue));
                            }
                            token
                        });
                    println!("EXPECTING {expecting:?}");
                    assert_eq!(cache_2.take(&server_name.to_string()), expecting);
                }
            }
        }
    }

    #[test]
    fn zero_max_server_names() {
        // test that this edge case doesn't panic
        let cache = TokenMemoryCache::new(0, 2);
        for i in 0..10 {
            cache.insert(&i.to_string(), Bytes::from(vec![i]));
            for j in 0..10 {
                assert!(cache.take(&j.to_string()).is_none());
            }
        }
    }

    #[test]
    fn zero_queue_length() {
        // test that this edge case doesn't panic
        let cache = TokenMemoryCache::new(256, 0);
        for i in 0..10 {
            cache.insert(&i.to_string(), Bytes::from(vec![i]));
            for j in 0..10 {
                assert!(cache.take(&j.to_string()).is_none());
            }
        }
    }
}
