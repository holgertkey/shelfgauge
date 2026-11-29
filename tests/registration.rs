//! The time of a new library's proof of work (V3 Phase 44), on this computer: a timing
//! check, run only by hand and with `--release` (it is ignored otherwise):
//!
//! `cargo test --release --test registration -- --ignored --nocapture`
//!
//! `SHELFGAUGE_POW_BITS` sets the bits (default 18, the hub's `registration_pow`),
//! `SHELFGAUGE_POW_RUNS` the challenges solved (default 10).

use std::time::Instant;

use shelfgauge::hub_client::Challenge;

#[test]
#[ignore = "a timing check: run by hand with --release"]
fn proof_of_work_timing() {
    let bits: u8 = std::env::var("SHELFGAUGE_POW_BITS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(18);
    let runs: u32 = std::env::var("SHELFGAUGE_POW_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    println!("{bits} bits, {runs} challenges, {cores} cores");
    for threads in [1, cores] {
        let mut times = Vec::new();
        for run in 0..runs {
            let bytes: Vec<u8> = (0..42u8).map(|b| b ^ run as u8).collect();
            let challenge = Challenge {
                text: String::new(),
                bytes,
                bits,
            };
            let started = Instant::now();
            let proof = challenge.solve(threads).unwrap();
            times.push(started.elapsed().as_secs_f64());
            assert!(shelfgauge_core::pow::check(
                &challenge.bytes,
                &proof.nonces,
                bits
            ));
        }
        times.sort_by(f64::total_cmp);
        let mean = times.iter().sum::<f64>() / times.len() as f64;
        println!(
            "{threads:>2} thread(s): mean {mean:.2} s, min {:.2} s, median {:.2} s, max {:.2} s",
            times[0],
            times[times.len() / 2],
            times[times.len() - 1]
        );
    }
}
