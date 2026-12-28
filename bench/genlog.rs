//! Write a random log to standard output: `genlog LINES [SEED]`.
//!
//! The first line alone has a latency of six digits, and the last alone one of five.

use std::io::{self, BufWriter, Write};

/// xorshift64*
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, limit: u64) -> u64 {
        (self.next() >> 32) % limit
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1).map(|arg| arg.parse().unwrap());
    let lines: u64 = args.next().expect("usage: genlog LINES [SEED]");
    let mut random = Random(args.next().unwrap_or(42));
    let mut out = BufWriter::with_capacity(1 << 20, io::stdout().lock());
    let mut micros: u64 = 0;
    for line in 0..lines {
        micros += random.below(17_000);
        let seconds = micros / 1_000_000;
        // Mostly 200, as in a log
        let status = random.pick(&[200, 200, 200, 200, 200, 200, 201, 204, 304, 404, 500, 503]);
        let (status, latency) = match line {
            0 => (500, 100_000 + random.below(900_000)),
            _ if line + 1 == lines => (503, 10_000 + random.below(90_000)),
            _ => (status, 1 + random.below(10) * random.below(1000)),
        };
        writeln!(
            out,
            "2026-12-{:02}T{:02}:{:02}:{:02}.{:06}Z {} {}[{}] req={:016x} ip=10.{}.{}.{} user=u{} \
             {} /api/v{}/{}/{} status={status} bytes={} latency={latency}us",
            1 + seconds / 86_400 % 31,
            seconds / 3600 % 24,
            seconds / 60 % 60,
            seconds % 60,
            micros % 1_000_000,
            random.pick(&["INFO ", "INFO ", "INFO ", "DEBUG", "WARN ", "ERROR"]),
            random.pick(&["gateway", "orders", "billing", "search", "auth"]),
            1000 + random.below(40),
            random.next(),
            random.below(256),
            random.below(256),
            random.below(256),
            random.below(1_000_000),
            random.pick(&["GET", "GET", "GET", "POST", "PUT", "DELETE"]),
            1 + random.below(3),
            random.pick(&["orders", "users", "items", "carts", "invoices", "sessions"]),
            random.below(10_000_000),
            random.below(100_000),
        )?;
    }
    out.flush()
}
