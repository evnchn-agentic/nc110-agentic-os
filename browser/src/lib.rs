//! Boots the NC110 agentic OS: a multiboot loader, the run loop around the CPU, and the functions the web page calls.
pub mod case;
pub mod cpu;
mod jit;
pub mod machine;

use cpu::{Cpu, Exit};
use machine::{Machine, RAM_LEN};

/// What the kernel is told on its command line; `q35fb` is its own switch for running in an emulator.
pub const CMDLINE: &str = "bmctl nic=mmio q35fb";

/// The kernel wants an SSH client key to start its control channel. Here it is the published test key of RFC 8032
/// (section 7.1, test 1), so nobody can mistake it for a real one.
pub const TEST_KEY: [u8; 72] = *b"NC110K1\n\
\x9d\x61\xb1\x9d\xef\xfd\x5a\x60\xba\x84\x4a\xf4\x92\xec\x2c\xc4\x44\x49\xc5\x69\x7b\x32\x69\x19\x70\x3b\xac\x03\x1c\xae\x7f\x60\
\xd7\x5a\x98\x01\x82\xb1\x0a\xb7\xd5\x4b\xfe\xd3\xc9\x64\x07\x3a\x0e\xe1\x72\xf3\xda\xa6\x23\x25\xaf\x02\x1a\x68\xf7\x07\x51\x1a";

/// `kernel` is the loadable part of the ELF (the `.all` section), linked at 1 MiB with a multiboot header in front.
pub fn boot(kernel: &[u8], cmdline: &str, random: fn(&mut [u8])) -> Result<Cpu, String> {
    let head: Vec<u32> = kernel.chunks_exact(4).take(8).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
    if head.len() < 8 || head[0] != 0x1BAD_B002 || head[0].wrapping_add(head[1]).wrapping_add(head[2]) != 0 {
        return Err("no multiboot header at the start of the kernel image".into());
    }
    let (load, end, entry) = (head[4] as usize, head[5] as usize, head[7]);
    if end - load != kernel.len() || head[6] as usize > RAM_LEN {
        return Err(format!("kernel image is {} bytes, its header says {}", kernel.len(), end - load));
    }
    let mut m = Machine::new(random);
    m.ram[load..end].copy_from_slice(kernel);
    const INFO: usize = 0x9000;
    let mut w32 = |a: usize, v: u32| m.ram[a..a + 4].copy_from_slice(&v.to_le_bytes());
    w32(INFO, 1 << 0 | 1 << 2 | 1 << 3 | 1 << 6);
    w32(INFO + 4, 639);
    w32(INFO + 8, (RAM_LEN as u32 >> 10) - 1024);
    w32(INFO + 16, 0x9800); // cmdline
    w32(INFO + 20, 1);
    w32(INFO + 24, 0x9100); // module list: the key
    w32(0x9100, 0x9400);
    w32(0x9104, 0x9400 + 72);
    w32(INFO + 44, 48); // memory map: low memory, then everything from 1 MiB
    w32(INFO + 48, 0x9200);
    for (i, (base, len)) in [(0u32, 0x9_FC00u32), (0x10_0000, RAM_LEN as u32 - 0x10_0000)].into_iter().enumerate() {
        let e = 0x9200 + i * 24;
        w32(e, 20);
        w32(e + 4, base);
        w32(e + 12, len);
        w32(e + 20, 1);
    }
    m.ram[0x9400..0x9400 + 72].copy_from_slice(&TEST_KEY);
    m.ram[0x9800..0x9800 + cmdline.len()].copy_from_slice(cmdline.as_bytes());
    let mut c = Cpu::new(m);
    c.rip = entry as u64;
    c.regs[0] = 0x2BAD_B002;
    c.regs[3] = INFO as u64;
    Ok(c)
}

/// Run until the guest clock reaches `until` (TSC ticks), executing about `budget` instructions (it stops at the end of a block or loop pass).
/// Budget = more to do now; Halt = asleep past `until`.
pub fn advance(c: &mut Cpu, until: u64, budget: u64) -> Exit {
    let stop = c.icount + budget;
    loop {
        if c.icount >= stop || c.tsc() >= until {
            return Exit::Budget;
        }
        let left = (until - c.tsc()) / c.m.ticks_per_instr + 1;
        match c.run(stop.min(c.icount + left)) {
            Exit::Halt => {
                let Some(d) = c.m.timer_deadline().filter(|_| c.iflag) else {
                    return Exit::Fault("halted with nothing to wake it".into());
                };
                if d > until {
                    // sleep on: come back to this same hlt
                    let (n, tpi) = (c.icount, c.m.ticks_per_instr);
                    c.m.set_time(n, until, tpi);
                    c.rip -= 1;
                    return Exit::Halt;
                }
                let (n, tpi) = (c.icount, c.m.ticks_per_instr);
                c.m.set_time(n, d, tpi);
                let v = c.m.timer_vector();
                c.interrupt(v);
            }
            Exit::Budget => {}
            e => return e,
        }
    }
}

// ---------------- the web page's side ----------------

#[cfg(target_arch = "wasm32")]
mod web {
    use super::*;
    use machine::{FB_LEN, TSC_PER_MS};

    #[link(wasm_import_module = "env")]
    extern "C" {
        fn host_random(p: *mut u8, n: usize);
    }

    static mut KERNEL: Vec<u8> = Vec::new();
    static mut CPU: Option<Cpu> = None;
    static mut MSG: Vec<u8> = Vec::new();

    fn cpu() -> &'static mut Cpu {
        unsafe { (*core::ptr::addr_of_mut!(CPU)).as_mut().expect("boot first") }
    }

    /// Memory accesses of compiled loops that are neither RAM nor screen writes.
    ///
    /// # Safety
    /// `c` is the pointer `Cpu::hot` gave to the loop; `hot` does not touch the Cpu until the loop returns.
    #[no_mangle]
    pub unsafe extern "C" fn slow_load(a: u64, sz: i32, c: *mut Cpu) -> u64 {
        (*c).ld(a, sz as u8)
    }

    /// # Safety
    /// As `slow_load`.
    #[no_mangle]
    pub unsafe extern "C" fn slow_store(a: u64, sz: i32, v: u64, c: *mut Cpu) {
        (*c).st(a, sz as u8, v);
    }

    /// 4 bytes of guest memory.
    #[no_mangle]
    pub extern "C" fn peek(a: usize) -> u32 {
        cpu().m.ram.get(a..a + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
    }

    /// Room for the kernel image; the page writes it there.
    #[no_mangle]
    pub extern "C" fn kernel_buffer(n: usize) -> *mut u8 {
        unsafe {
            KERNEL = vec![0; n];
            (*core::ptr::addr_of_mut!(KERNEL)).as_mut_ptr()
        }
    }

    /// Power on (again). 1 = running, 0 = see `message`.
    #[no_mangle]
    pub extern "C" fn power_on() -> i32 {
        unsafe {
            CPU = None; // free the old machine's memory first
            match boot(&*core::ptr::addr_of!(KERNEL), CMDLINE, |b| host_random(b.as_mut_ptr(), b.len())) {
                Ok(c) => {
                    CPU = Some(c);
                    1
                }
                Err(e) => {
                    MSG = e.into_bytes();
                    0
                }
            }
        }
    }

    /// Start a slice: the guest clock jumps forward to at least `ms` since power-on.
    #[no_mangle]
    pub extern "C" fn sync(ms: f64, rtc: f64, ticks_per_instr: u32) {
        let c = cpu();
        c.m.rtc = rtc as u64;
        let n = c.icount;
        c.m.set_time(n, (ms * TSC_PER_MS as f64) as u64, ticks_per_instr.max(1) as u64);
    }

    /// 0 = more to do, 1 = asleep until later, 2 = the machine reset itself, 3 = stopped, see `message`.
    #[no_mangle]
    pub extern "C" fn run(until_ms: f64, budget: u32) -> i32 {
        match advance(cpu(), (until_ms * TSC_PER_MS as f64) as u64, budget as u64) {
            Exit::Budget => 0,
            Exit::Halt => 1,
            Exit::Reset => 2,
            Exit::Fault(e) => {
                unsafe { MSG = e.into_bytes() };
                3
            }
        }
    }

    #[no_mangle]
    pub extern "C" fn guest_ms() -> f64 {
        cpu().tsc() as f64 / TSC_PER_MS as f64
    }

    #[no_mangle]
    pub extern "C" fn instructions() -> f64 {
        cpu().icount as f64
    }

    #[no_mangle]
    pub extern "C" fn key(scancode: u32) {
        cpu().m.key(scancode as u8);
    }

    #[no_mangle]
    pub extern "C" fn mouse(dx: i32, dy: i32, buttons: u32) -> i32 {
        cpu().m.mouse(dx, dy, buttons as u8) as i32
    }

    /// 1 = the program is waiting for time to pass, so it is not in the middle of drawing.
    #[no_mangle]
    pub extern "C" fn waiting() -> i32 {
        let c = cpu();
        c.m.waiting(c.icount) as i32
    }

    #[no_mangle]
    pub extern "C" fn screen_on() -> i32 {
        cpu().m.screen_on() as i32
    }

    /// 1024x600 pixels, converted from the guest's BGRX to the canvas's RGBA. Null = the same picture as last time.
    #[no_mangle]
    pub extern "C" fn screen() -> *const u32 {
        static mut RGBA: Vec<u32> = Vec::new();
        let fb = &cpu().m.fb[..FB_LEN - 4096];
        unsafe {
            let out = &mut *core::ptr::addr_of_mut!(RGBA);
            out.resize(1024 * 600, 0);
            let mut changed = 0;
            for (o, p) in out.iter_mut().zip(fb.chunks_exact(4)) {
                let v = u32::from_le_bytes([p[2], p[1], p[0], 255]);
                changed |= *o ^ v;
                *o = v;
            }
            if changed != 0 { out.as_ptr() } else { core::ptr::null() }
        }
    }

    /// Moves the serial output so far into the message buffer and returns its length.
    #[no_mangle]
    pub extern "C" fn take_serial() -> usize {
        unsafe {
            MSG = std::mem::take(&mut cpu().m.serial);
            message_len()
        }
    }

    #[no_mangle]
    pub extern "C" fn message() -> *const u8 {
        unsafe { (*core::ptr::addr_of!(MSG)).as_ptr() }
    }

    #[no_mangle]
    pub extern "C" fn message_len() -> usize {
        unsafe { (*core::ptr::addr_of!(MSG)).len() }
    }

    /// Tests of the compiled loops (test/loops.mjs); not in the page's build.
    #[cfg(feature = "test")]
    mod test {
        use super::*;

        static mut BUF: Vec<u8> = Vec::new();

        fn put(v: Vec<u8>) -> *const u8 {
            unsafe {
                BUF = v;
                (*core::ptr::addr_of!(BUF)).as_ptr()
            }
        }

        #[no_mangle]
        pub extern "C" fn test_buffer() -> *const u8 {
            unsafe { CPU = Some(Cpu::new(Machine::new(|_| {}))) };
            put(vec![0; case::LEN])
        }

        /// Loads the case in the buffer; returns the length of the module now in `message`, 0 = not translated.
        #[no_mangle]
        pub extern "C" fn test_compile() -> usize {
            case::load(cpu(), unsafe { &*core::ptr::addr_of!(BUF) });
            unsafe { MSG = cpu().compile_one(case::CODE).unwrap_or_default() };
            message_len()
        }

        #[no_mangle]
        pub extern "C" fn test_run(slot: u32) {
            cpu().run_loop(slot);
        }

        /// The result of the case, in `message`.
        #[no_mangle]
        pub extern "C" fn test_result(status: u32) {
            unsafe { MSG = case::result(cpu(), status as u8) };
        }

        #[no_mangle]
        pub extern "C" fn test_screen() -> *const u8 {
            cpu().m.fb.as_ptr()
        }

        #[no_mangle]
        pub extern "C" fn test_ram() -> *const u8 {
            cpu().m.ram.as_ptr()
        }
    }
}
