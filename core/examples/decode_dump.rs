use graft_core::interp::decode;
fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("path");
    use std::io::{BufRead, BufReader};
    let f = std::fs::File::open(&path).unwrap();
    for line in BufReader::new(f).lines() {
        if let Ok(w) = u32::from_str_radix(line.unwrap().trim(), 16) {
            println!("{:08x} {:?}", w, decode(w));
        }
    }
}
