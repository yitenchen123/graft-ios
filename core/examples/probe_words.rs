//! Decode a handful of instruction words and print the resulting variant.
//! Usage: probe_words 0x92403d08 0xab081138 ...
use graft_core::interp::decode;

fn main() {
    for a in std::env::args().skip(1) {
        let w = u32::from_str_radix(a.trim_start_matches("0x"), 16).unwrap();
        match decode(w) {
            Ok(i) => println!("{w:#010x} -> {i:?}"),
            Err(e) => println!("{w:#010x} -> ERR {e:?}"),
        }
    }
}
