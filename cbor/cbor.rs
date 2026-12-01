//! A fast, low-level CBOR (RFC 8949) codec.
//!
//! This crate is organised around four pieces:
//!
//! - [`Encoder`] and [`Decoder`] for direct, type-directed encoding and
//!   decoding without an intermediate representation.
//! - The [`Encode`] and [`Decode`] traits, which can be derived with
//!   `#[derive(Encode, Decode)]` (feature `derive`).
//! - `Value` and [`RawValue`] for dynamic data and validated pass-through
//!   bytes.
//!
//! # Quick start
//!
//! ```
//! # #[cfg(all(feature = "derive", feature = "alloc"))]
//! # {
//! use cbor::{Decode, Encode};
//!
//! #[derive(Debug, PartialEq, Encode, Decode)]
//! struct Point {
//!     x: f64,
//!     y: f64,
//! }
//!
//! let point = Point { x: 1.5, y: -2.0 };
//! let bytes = cbor::to_vec(&point);
//! let decoded: Point = cbor::from_slice(&bytes).unwrap();
//! assert_eq!(point, decoded);
//! # }
//! ```
//!
//! # Wire format
//!
//! Derived structs are encoded as CBOR maps with text keys by default. Use
//! `#[cbor(array)]` for positional arrays and `#[cbor(key = N)]` for
//! integer-keyed maps (COSE style). Enums use external tagging by default.
//!
//! `Vec<T>` and `&[T]` are encoded as CBOR arrays. To encode a `Vec<u8>` or
//! `&[u8]` field as a CBOR byte string, annotate it with `#[cbor(bytes)]`.
//! The optional `bytes` feature integrates `bytes::Bytes` and
//! `bytes::BytesMut`, which are always encoded as byte strings.
//!
//! # Features
//!
//! | Feature | Default | Description |
//! |---------|---------|-------------|
//! | `std` | yes | Standard library, `std::io` helpers and `HashMap` support. |
//! | `alloc` | via `std` | `Vec`, `String`, `Value`, `RawValueBuf` and the owned APIs. |
//! | `derive` | no | `#[derive(Encode, Decode)]`. |
//! | `heapless` | no | Implementations for `heapless` containers. |
//! | `small_collections` | no | Implementations for `SmallVec`/`SmallString`. |
//! | `bytes` | no | Implementations for `bytes::Bytes`/`BytesMut`. |
//!
//! # Performance
//!
//! Text validation and `&str` construction go through the stdx [`utf8`] crate.
//! On `aarch64` it uses NEON, on `x86_64` it detects AVX2 at runtime with the
//! `std` feature, and on `wasm32` it uses SIMD128 when enabled. Other targets,
//! and inputs shorter than 64 bytes, use the standard library implementation.
//!
//! `to_vec_into` and `reader::read_item_into` reuse caller-provided buffers,
//! which avoids one allocation per encoded or streamed item.
//!
//! # no_std
//!
//! With `default-features = false`, the crate is `no_std` and has no heap
//! dependency. Encoding into a fixed buffer, decoding borrowed types,
//! `encoded_len`, `skip`, `validate` and `RawValue` all work without an
//! allocator. Enable `alloc` for `Value`, `String`, `Vec` and `to_vec`.
//!
//! # Deterministic encoding
//!
//! `to_canonical_vec` and [`to_canonical_slice`] enable deterministic
//! mode. Derived maps are emitted in RFC 8949 core-deterministic key order at
//! compile time, so they are deterministic even in the normal mode; the
//! canonical mode additionally sorts dynamic maps. Floats always use the
//! shortest form and NaNs are always canonicalized.
//!
//! The infallible canonical functions trust the [`Encode`] implementation.
//! `try_to_canonical_vec`, `try_to_canonical_vec_into` and
//! [`try_to_canonical_slice`] encode and then run [`validate_canonical`], so
//! they reject duplicate or collapsing map keys, unsorted manual encoders,
//! indefinite-length output, and malformed items. Use them for signing and
//! hashing.
//!
//! # Struct and enum encoding
//!
//! The default representation is a text-key map:
//!
//! ```
//! # #[cfg(all(feature = "derive", feature = "alloc"))]
//! # {
//! use cbor::{Decode, Encode};
//!
//! #[derive(Encode, Decode)]
//! struct Point { x: f64, y: f64 }
//!
//! let bytes = cbor::to_vec(&Point { x: 1.0, y: 2.0 });
//! let value: cbor::Value = cbor::from_slice(&bytes).unwrap();
//! assert!(value.get(&"x".into()).is_some());
//! # }
//! ```
//!
//! Positional arrays are smaller and faster:
//!
//! ```
//! # #[cfg(all(feature = "derive", feature = "alloc"))]
//! # {
//! use cbor::{Decode, Encode};
//!
//! #[derive(Encode, Decode)]
//! #[cbor(array)]
//! struct Vec3(f64, f64, f64);
//!
//! let bytes = cbor::to_vec(&Vec3(1.0, 2.0, 3.0));
//! assert_eq!(bytes[0], 0x83);
//! # }
//! ```
//!
//! Integer keys are intended for protocols such as COSE (RFC 9052):
//!
//! ```
//! # #[cfg(all(feature = "derive", feature = "alloc"))]
//! # {
//! use cbor::{Decode, Encode};
//!
//! #[derive(Encode, Decode)]
//! #[cbor(tag = 18)]
//! struct Sign1 {
//!     #[cbor(key = 1)]
//!     protected: Vec<u8>,
//!     #[cbor(key = 4)]
//!     kid: Vec<u8>,
//! }
//! # }
//! ```
//!
//! Enums use external tagging by default. Use
//! `#[cbor(array)]` for a compact `[variant_index, fields...]` form,
//! `#[cbor(index_only)]` for a bare integer variant index,
//! `#[cbor(tagged)]` for `[variant_index, {field_key: value, ...}]`, or
//! `#[cbor(key = N)]` on variants for an integer-keyed map.
//!
//! Named fields of map-mode variants use text keys by default. Adding
//! `#[cbor(key = N)]` to any field switches that variant's payload to an
//! integer-keyed map; every non-skipped field must then have a key:
//!
//! ```
//! # #[cfg(all(feature = "derive", feature = "alloc"))]
//! # {
//! use cbor::{Decode, Encode};
//!
//! #[derive(Encode, Decode)]
//! enum Message {
//!     #[cbor(key = 1)]
//!     Data {
//!         #[cbor(key = 0)]
//!         id: u64,
//!         #[cbor(key = 1)]
//!         body: String,
//!     },
//! }
//!
//! assert_eq!(
//!     cbor::to_vec(&Message::Data { id: 7, body: "hi".into() }),
//!     vec![0xa1, 0x01, 0xa2, 0x00, 0x07, 0x01, 0x62, b'h', b'i'],
//! );
//! # }
//! ```
//!
//! Map keys are emitted in canonical order by default; use
//! `#[cbor(declaration_order)]` to keep declaration order. Named map fields
//! support `#[cbor(skip)]`, `#[cbor(skip_if_none)]` and
//! `#[cbor(skip_if = "...")]`. Tuple variant payloads are positional arrays:
//! `#[cbor(skip)]` emits `null` to preserve positions, while conditional
//! omission is only supported on map fields (named variant fields, tagged
//! fields and structs).
//!
//! Attributes that have no meaning for a representation are rejected at
//! compile time instead of being silently ignored. For example, `key` is
//! rejected on array fields and tuple payloads, `index` is rejected in map
//! modes, and `rename` is rejected where integer keys are emitted.
//!
//! # Byte strings
//!
//! `Vec<T>` and `&[T]` are CBOR arrays. Annotate a `Vec<u8>`, `&[u8]` or
//! `Option<Vec<u8>>` field with `#[cbor(bytes)]` to encode it as a byte string
//! (`None` becomes CBOR `null`), or use `bytes::Bytes`/`bytes::BytesMut` with
//! the `bytes` feature.
//!
//! Borrowed byte-slice fields must use `#[cbor(bytes)]`. A CBOR array of `u8`
//! values is not contiguous, so `&[u8]` cannot be decoded from an array
//! without copying; the derive rejects a bare `&[u8]` field to avoid an
//! encode/decode asymmetry. `Cow<'_, str>` encodes as text, and `Cow<'_, [u8]>`
//! encodes as a byte string; both decode definite input without copying and
//! own indefinite-length input.
//!
//! # Security
//!
//! Decoding is bounded: [`Options::max_depth`] limits recursion in `skip`,
//! `Value`, derived types and validation. [`Options::max_container_entries`]
//! optionally caps the number of entries in an array or map, and rejects
//! indefinite-length containers while it is set. Byte/text/array/map lengths
//! are checked against the remaining input before use, and collection
//! preallocation is capped so a forged length cannot trigger a huge allocation.
//! Some helpers use their own fixed limits: `reader::read_item` uses 64 and
//! diagnostic formatting uses 128.
//!
//! Duplicate keys are rejected by default for the native typed maps
//! (`BTreeMap`, `HashMap`, `Map`) and always for derived maps. `cbor::Map`
//! duplicate checking is quadratic per map, so the decoder enforces a shared
//! [`Options::max_duplicate_checks`] budget; the default is
//! [`DEFAULT_MAX_DUPLICATE_CHECKS`] (the cost of one
//! [`DEFAULT_MAX_MAP_ENTRIES`]-entry map). Decoding into `Value` is
//! order-preserving and keeps duplicate keys; `Options::duplicate_keys` does
//! not apply there.
//!
//! [`validate_canonical`] detects duplicate keys by comparing deterministic
//! encodings. It does **not** apply RFC 8949 section 5.6.1 semantic
//! equivalence for `-0.0` and `0.0`: a canonical map may contain both. Typed
//! maps use Rust equality, which treats them as equal but treats `NaN` as not
//! equal to itself.
//!
//! [`RawValue`] obtained from a decoder is validated as one well-formed item,
//! including UTF-8 text validity. [`validate_canonical`] additionally checks the
//! strict deterministic form, including preferred bignum serialization.

#![cfg_attr(not(feature = "std"), no_std)]
#![deny(missing_docs)]
#![forbid(unsafe_code)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod bytes;
#[cfg(feature = "bytes")]
mod bytes_impl;
mod canonical;
mod data;
mod decode;
mod diag;
mod encode;
mod error;
mod float;
#[cfg(feature = "heapless")]
mod heapless_impl;
mod raw;
#[cfg(feature = "small_collections")]
mod small_collections_impl;
mod tagged;
#[cfg(feature = "alloc")]
mod value;

#[cfg(feature = "alloc")]
pub use crate::diag::to_diagnostic_string;
#[cfg(feature = "alloc")]
pub use crate::encode::{
    to_canonical_vec, to_canonical_vec_into, to_vec, to_vec_into, to_vec_with_capacity, try_to_canonical_vec,
    try_to_canonical_vec_into,
};
#[cfg(feature = "std")]
pub use crate::encode::{to_canonical_writer, to_writer};
#[cfg(feature = "alloc")]
pub use crate::raw::RawValueBuf;
#[cfg(feature = "alloc")]
pub use crate::value::{Bignum, Map, Value};
pub use crate::{
    bytes::DecodeBytes,
    canonical::{
        KeyOrder, validate, validate_canonical, validate_canonical_with, validate_prefix, validate_prefix_with,
        validate_sequence,
    },
    data::{Integer, Simple, Tag, Type, tags},
    decode::{
        BytesIter, DEFAULT_MAX_DUPLICATE_CHECKS, DEFAULT_MAX_MAP_ENTRIES, Decode, Decoder, DuplicateKeys, Options,
        TextIter, from_slice, from_slice_prefix, from_slice_with_options,
    },
    diag::to_diagnostic,
    encode::{
        Count, Encode, Encoder, Write, encoded_len, f64_to_half, half_to_f64, shortest_float, to_canonical_slice,
        to_slice, try_to_canonical_slice,
    },
    error::{Error, ErrorKind, Result},
    raw::RawValue,
    tagged::{Tagged, TaggedValue},
};

#[cfg(feature = "std")]
pub mod reader;

#[cfg(feature = "derive")]
pub use cbor_derive::{Decode, Encode};
