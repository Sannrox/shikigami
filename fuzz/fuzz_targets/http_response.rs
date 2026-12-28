//! Bytes a model endpoint answers a chat completion with.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| shikigami_http::fuzz_response_body(data));
