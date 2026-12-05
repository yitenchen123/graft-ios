//! Decoder coverage checker: feeds `"<hex word> <count>"` lines from a file to
//! `decode` and reports the undecodable ones with their weights.
//!
//! Usage: check_words <words.txt> [top]

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("words file");
    let top: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(40);
    let text = std::fs::read_to_string(path).expect("read");

    let mut total = 0u64;
    let mut bad = 0u64;
    let mut hits: Vec<(u32, u64)> = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(w), Some(n)) = (it.next(), it.next()) else {
            continue;
        };
        let Ok(w) = u32::from_str_radix(w, 16) else {
            continue;
        };
        let Ok(n) = n.parse::<u64>() else { continue };
        total += n;
        if graft_core::interp::decode(w).is_err() {
            bad += n;
            hits.push((w, n));
        }
    }
    hits.sort_by(|a, b| b.1.cmp(&a.1));
    println!(
        "total={total} undecodable={bad} ({:.2}%) distinct={}",
        bad as f64 * 100.0 / total.max(1) as f64,
        hits.len()
    );
    for (w, n) in hits.iter().take(top) {
        println!("{w:#010x} {n}");
    }
}
