#![no_main]

use bytes::Bytes;
use http::Uri;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(uri) = Uri::try_from(data) else {
        return;
    };
    let _ = uri.scheme();
    let _ = uri.authority();
    let _ = uri.path();
    let _ = uri.query();
    let _ = uri.path_and_query();
    let _ = uri.is_authority_form();
    let _ = uri.as_str();

    // The owned-buffer path must accept exactly the same inputs.
    let owned = Uri::try_from(Bytes::copy_from_slice(data));
    assert_eq!(owned.is_ok(), Uri::try_from(data).is_ok());
});
