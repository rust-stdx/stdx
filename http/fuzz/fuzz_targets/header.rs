#![no_main]

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    let split = data.len() / 2;
    let name = HeaderName::from_bytes(&data[..split]);
    let value = HeaderValue::from_bytes(&data[split..]);

    if let (Ok(name), Ok(value)) = (&name, &value) {
        let mut map = HeaderMap::new();
        let _ = map.try_append(name.clone(), value.clone());
        let _ = map.try_append(name.clone(), value.clone());
        let _ = map.get(name);
        let _ = map.get_all(name.clone()).iter().count();
        let _ = map.remove(name);
    }

    // Exercise the owned-buffer validation path used by HPACK and QPACK.
    let _ = HeaderValue::from_maybe_shared(Bytes::copy_from_slice(&data[split..]));
    let _ = HeaderValue::from_maybe_shared(Bytes::copy_from_slice(data));
});
