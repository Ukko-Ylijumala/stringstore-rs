# stringstore

A memory-efficient, thread-safe string interning library for Rust with stable `u32` indices.

> **Status: heavily WIP.** This crate is pre-1.0 (currently `0.3.x`) and *not* published to crates.io. APIs, internal layout, error variants, and tokenizer behavior may all change without notice. The structured-text parser (`Parser`, `StructuredLine`, `TextElement` in `src/structured.rs`) is the newest and least settled part; its design and open questions are in [`doc/design/structured-text.md`](doc/design/structured-text.md). If you depend on this crate, pin to an exact git rev.

## What it does

`UniqueStrStore` stores each distinct string once and hands out a stable `u32` index for it. Subsequent inserts of the same string return the same index. Both lookup-by-index and lookup-by-content are O(1) average.

Indices are append-only — once assigned, an index never changes and never points to a different string. There is no removal API.

The first 256 indices are reserved for ISO-8859-1 codepoints (with `""` at index 0). Single-character ASCII / Latin-1 strings short-circuit the hash map entirely, so common tokens like spaces and punctuation are essentially free to insert.

## Quick example

```rust
use stringstore::UniqueStrStore;

let store = UniqueStrStore::new();
assert_eq!(store.len(), 256); // ISO-8859-1 codepoints are pre-populated

let hello = store.insert("Hello, world!");
assert_eq!(hello, 256); // first user-inserted string

// inserting again returns the same index
assert_eq!(store.insert("Hello, world!"), hello);

// retrieve by index
assert_eq!(store.get(hello).unwrap(), "Hello, world!");

// internal consistency check (panics in debug, returns Err in release)
store.validate_contents().expect("store is consistent");
```

The crate also provides:

- `insert_many` / `try_insert_many` — intern a batch of strings, taking the writer mutex at most once for the whole batch; much faster than per-string inserts when many threads add new strings at once.
- `split_and_store` / `split_and_store_multi` — split a string on one or more delimiters and intern each part.
- `store_path` — normalize a filesystem path and intern each segment.
- `reconstruct` — rebuild the original string from a slice of indices.
- `StoredStr<'a>` — a safe handle that derefs to `&str`.
- `Parser` — parses a line of log-like text into a `StructuredLine` of 16-byte `TextElement`s: words interned, numbers, IP addresses, dates, times and hex as native values, delimiters and enclosures kept. Opt-in heuristics (`Recognizer::ALL`) add URLs, emails, hostnames, sentences and timestamps. Lossless: `line.with_store(&store).to_string()` is the input. Feature `structured`, on by default.
- `tokenize_with` / `ScanRules` — the scanner behind it: literal delimiters, run characters and enclosure pairs.
- `StoredStrPtr` — a raw-pointer handle for callers who can guarantee the store outlives the pointer.

## Installation

```toml
[dependencies]
stringstore = { git = "https://github.com/Ukko-Ylijumala/stringstore-rs" }
```

The crate pulls in a few git-pinned dependencies under the same author (`custom_xxh3`, `miniutils`, `timesince`, and a fork of `size-of`). They are required for the crate to build.

## Features

- `structured` *(on by default)* — the structured-text parser and model in `src/structured.rs`; pulls in the `timesince` dependency. Disable with `default-features = false` for a plain string store.
- `size_of` *(off by default)* — implements `size_of::SizeOf` for `UniqueStrStore`, allowing memory footprint accounting. Requires the forked `size-of` git dependency.
- `xxh128` *(off by default)* — 128-bit xxh3 index keys instead of 64-bit. Makes hash collisions negligible, so duplicate inserts skip the content check (a read of the stored string), at the cost of doubling the per-entry size of the index map. The default 64-bit key with verification is the memory-efficient choice for regular use.
- `spill` *(off by default, mutually exclusive with `xxh128`)* — 64-bit keys, but two distinct strings with the same key are both stored (the second through a small side table) instead of panicking the insert, and `contains` / `idx` compare contents instead of trusting the hash. For stores fed strings an outsider can choose, since a 64-bit collision under the fixed secret is cheap to construct. Costs a read of the stored string on every lookup hit.

## Design

See [`doc/design/`](doc/design/README.md) for per-feature design notes — storage layout, concurrency model, unsafe pointer contract, tokenization, and the splitting/path encoding. These are the documents to read before contributing.

## Limitations

- No string removal or modification (this is what makes the index stability and unsafe pointer surface sound — see [`doc/design/unsafe-pointers.md`](doc/design/unsafe-pointers.md)).
- No partial deduplication; substrings of stored strings are not themselves shared.
- Maximum user-inserted unique strings: `u32::MAX - 256`. `insert` / `insert_many` panic on overflow; `try_insert` / `try_insert_many` return `StoreFull` instead.
- Delimiter matching in `tokenize` / `split_and_store_multi` is leftmost-first with the earliest delimiter in the slice winning, so the order of overlapping delimiters matters. See [`doc/design/tokenization.md`](doc/design/tokenization.md).

## License

Copyright (c) 2024-2025 Mikko Tanner. Licensed under MIT OR Apache-2.0.

## Contributing

Issues and pull requests are welcome. Because the project is WIP, please open an issue to discuss any non-trivial change before sending a patch — internal layout is still in flux.
