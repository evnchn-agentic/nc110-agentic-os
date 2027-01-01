//! The same emulator without a browser, for tests. Virtual time: sleeping costs nothing.
//!   nc110-emu run <kernel.bin> [wait:MS | key:XX | shot:FILE.ppm | mouse:DX,DY | rows:MS,FILE]...
//!                               boots, then follows the script (rows: a hash of every screen row, every 4 ms for MS)
//!   nc110-emu fuzz <cases >results                                                   see test/fuzz.py
use nc110_browser::{advance, boot, case, cpu::Cpu, cpu::Exit, machine::*, CMDLINE};
use std::io::{Read, Write};

/// Fixed-seed noise, so a run can be repeated.
fn noise(b: &mut [u8]) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static S: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    for x in b {
        let mut s = S.load(Relaxed);
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        S.store(s, Relaxed);
        *x = (s >> 32) as u8;
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(String::as_str) {
        Some("run") if a.len() > 2 => run(&a[2], &a[3..]),
        Some("fuzz") => fuzz(),
        _ => {
            eprintln!("usage: nc110-emu run <kernel.bin> [wait:MS|key:XX|mouse:DX,DY|shot:F.ppm]... | fuzz");
            std::process::exit(2);
        }
    }
}

fn run(kernel: &str, script: &[String]) {
    let image = std::fs::read(kernel).expect("kernel image");
    let mut c = boot(&image, &std::env::var("CMDLINE").unwrap_or(CMDLINE.into()), noise).expect("boot");
    c.m.rtc = 1_798_761_600; // 2027-01-01 00:00
    if let Ok(t) = std::env::var("TICKS") {
        c.m.ticks_per_instr = t.parse().unwrap(); // guest clock ticks per instruction: lower = a faster guest CPU
    }
    let mut now = 0u64;
    let t0 = std::time::Instant::now();
    for s in script {
        let (cmd, arg) = s.split_once(':').expect("cmd:arg");
        let mut wait = |c: &mut Cpu, ms: u64| {
            now += ms * TSC_PER_MS;
            loop {
                match advance(c, now, u64::MAX >> 1) {
                    Exit::Budget if c.tsc() < now => {}
                    Exit::Budget | Exit::Halt => break,
                    e => {
                        finish(c, t0);
                        eprintln!("stopped: {e:?}");
                        std::process::exit(1);
                    }
                }
            }
        };
        match cmd {
            "wait" => wait(&mut c, arg.parse().unwrap()),
            "rows" => {
                let (ms, file) = arg.split_once(',').unwrap();
                let mut seen = std::collections::BTreeSet::new();
                for _ in 0..ms.parse::<u64>().unwrap() / 4 {
                    wait(&mut c, 4);
                    for (y, row) in c.m.fb[..1024 * 600 * 4].chunks_exact(4096).enumerate() {
                        // FNV-1a over 32-bit pixels
                        let h = row.chunks_exact(4).fold(0xCBF2_9CE4_8422_2325u64, |h, p| {
                            (h ^ (u32::from_le_bytes(p.try_into().unwrap()) & 0xFF_FFFF) as u64).wrapping_mul(0x100_0000_01B3)
                        });
                        seen.insert((y as u32, h));
                    }
                }
                std::fs::write(file, seen.iter().map(|(y, h)| format!("{y} {h:x}\n")).collect::<String>()).unwrap();
            }
            "key" => {
                let k = u8::from_str_radix(arg, 16).unwrap();
                c.m.key(k);
                c.m.key(k | 0x80);
            }
            "mouse" => {
                let (x, y) = arg.split_once(',').unwrap();
                c.m.mouse(x.parse().unwrap(), y.parse().unwrap(), 0);
            }
            "shot" => {
                let mut o = b"P6\n1024 600\n255\n".to_vec();
                c.m.fb[..1024 * 600 * 4].chunks_exact(4).for_each(|p| o.extend([p[2], p[1], p[0]]));
                std::fs::write(arg, o).unwrap();
            }
            _ => panic!("unknown script step {s}"),
        }
    }
    finish(&mut c, t0);
}

fn finish(c: &mut Cpu, t0: std::time::Instant) {
    std::io::stdout().write_all(&c.m.serial).unwrap();
    let s = t0.elapsed().as_secs_f64();
    eprintln!("{} M instructions in {s:.2} s = {:.0} M/s; guest clock {:.1} s; unanswered accesses {:x?}",
        c.icount / 1_000_000, c.icount as f64 / s / 1e6, c.tsc() as f64 / TSC_PER_MS as f64 / 1000.0, c.m.unknown);
}

fn fuzz() {
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).unwrap();
    let mut c = Cpu::new(Machine::new(noise));
    let mut out = Vec::new();
    for t in input.chunks_exact(case::LEN) {
        case::load(&mut c, t);
        let r = c.step_one(case::CODE);
        out.extend(case::result(&c, match r { None => 0, Some(Exit::Fault(_)) => 2, _ => 1 }));
    }
    std::io::stdout().write_all(&out).unwrap();
}
