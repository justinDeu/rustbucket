## Plan for the cache layer

The **fast path** reads from `Cache::get` and falls back to the store. See [the design note](https://example.com/design) for *why* it is ordered this way.

1. Add the `Cache` type in `src/cache.rs`
2. Wire it into `Store::open`
3. Cover it with tests:
   - hit and miss
   - eviction under pressure

```rust
pub struct Cache {
    map: HashMap<Key, Value>,
}

impl Cache {
    pub fn get(&self, key: &Key) -> Option<&Value> {
        self.map.get(key)
    }
}
```

| step | cost | notes |
|------|-----:|-------|
| lookup | 12ns | hot path |
| fill | 3us | allocates |

> Measured on a laptop, not a benchmark.

Next I will run `cargo test` and report back. Anything else you want covered?
