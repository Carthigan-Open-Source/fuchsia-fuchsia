# smallvec-litemap

A [`SmallVec`](https://docs.rs/smallvec)-backed store for [`litemap::LiteMap`].

## Overview

`SmallVecStore<K, V, const N: usize>` is a transparent newtype wrapper around
`SmallVec<[(K, V); N]>` that implements the `litemap::store` traits, along with
the `SmallVecLiteMap<K, V, const N: usize>` type alias.

Up to `N` entries are stored inline without heap allocation; inserting a
`(N + 1)`-th distinct key spills to the heap like `SmallVec`.

This wrapper exists because Rust's orphan rule prevents implementing
`litemap::store` traits directly on `smallvec::SmallVec` outside both crates.

## Example

```rust
use smallvec_litemap::SmallVecLiteMap;

let mut map = SmallVecLiteMap::<u32, &str, 2>::new();
map.insert(2, "two");
map.insert(1, "one");
assert_eq!(map.get(&1), Some(&"one"));
```
