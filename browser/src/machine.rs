//! Everything around the CPU that the NC110 kernel talks to, and nothing else: a q35-shaped PC as QEMU presents it
//! (the kernel's `q35fb` mode), with a Bochs VBE screen, PS/2 keyboard and mouse, the APIC timer, PIT channel 2, the
//! ACPI PM timer, the TCO watchdog registers, the CMOS clock, COM1 and an RTL8139 with nobody on the other end.
use std::collections::VecDeque;

pub const RAM_LEN: usize = 64 << 20;
pub const FB_BASE: u64 = 0xFD00_0000;
pub const FB_LEN: usize = 1024 * 600 * 4 + 4096;
pub const TSC_PER_MS: u64 = 1_660_000; // the netbook's Atom N570: 1.66 GHz
const APIC_PER_MS: u64 = 62_500; // timer input / 16
const APIC: u64 = 0xFEE0_0000;
const RCBA: u64 = 0xFED1_C000;
const NIC: u64 = 0xFEBC_0000;
const PMBASE: u16 = 0x600;
const TCO: u16 = PMBASE + 0x60;

pub struct Machine {
    pub ram: Vec<u8>,
    pub fb: Vec<u8>,
    pub reset: bool,
    pub serial: Vec<u8>,
    /// Local time as seconds since 1970, set by the host before each slice.
    pub rtc: u64,
    /// Fills a buffer with random bytes from the host.
    pub random: fn(&mut [u8]),
    noise: Vec<u8>,
    noise_at: usize,
    pub unknown: Vec<(char, u64)>, // accesses nothing answers, once each, for debugging
    // time: tsc = base + (icount - icount0) * per_instr
    tsc_base: u64,
    icount0: u64,
    clock_read: u64, // instruction count at the last RDTSC, and how many came close together before it
    clock_spins: u32,
    pub ticks_per_instr: u64,
    // PCI
    pci_addr: u32,
    lpc: [u32; 64],
    vga: [u32; 64],
    nic_cfg: [u32; 64],
    // Bochs VBE
    vbe_index: u16,
    vbe: [u16; 16],
    // i8042
    kbd_cmd: u8, // command byte
    pending: u8, // controller command waiting for its data byte
    queue: VecDeque<(u8, bool)>, // (byte, from the mouse)
    mouse_on: bool,
    mouse_rate_next: bool,
    mouse_rates: [u8; 3],
    mouse_id: u8,
    // timers
    pit_count: u16,
    pit_hi: bool,
    port61: u8,
    pit_start: u64,
    apic: [u32; 0x40],
    apic_start: u64,
    gcs: u32,
    tco: [u16; 16],
    tco_start: u64,
    smi_en: u32,
    cmos: u8,
    nic: [u8; 256],
}

impl Machine {
    pub fn new(random: fn(&mut [u8])) -> Machine {
        let (mut lpc, mut vga, mut nic_cfg) = ([0u32; 64], [0u32; 64], [0u32; 64]);
        lpc[0] = 0x2918_8086;
        lpc[2] = 0x0601_0002;
        lpc[0x40 / 4] = PMBASE as u32 | 1;
        lpc[0xF0 / 4] = RCBA as u32 | 1;
        vga[0] = 0x1111_1234;
        vga[2] = 0x0300_0002;
        vga[4] = FB_BASE as u32 | 8;
        nic_cfg[0] = 0x8139_10EC;
        nic_cfg[2] = 0x0200_0020;
        nic_cfg[4] = 0xC001;
        nic_cfg[5] = NIC as u32;
        let mut nic = [0u8; 256];
        nic[..6].copy_from_slice(&[0x52, 0x54, 0x00, 0x4E, 0x43, 0x11]);
        Machine {
            ram: vec![0; RAM_LEN], fb: vec![0; FB_LEN], reset: false, serial: Vec::new(), rtc: 0, random,
            noise: vec![0; 4096], noise_at: 4096, unknown: Vec::new(),
            tsc_base: 0, icount0: 0, clock_read: 0, clock_spins: 0, ticks_per_instr: 8,
            pci_addr: 0, lpc, vga, nic_cfg, vbe_index: 0, vbe: [0; 16],
            kbd_cmd: 0x61, pending: 0, queue: VecDeque::new(), mouse_on: false, mouse_rate_next: false, mouse_rates: [0; 3], mouse_id: 0,
            pit_count: 0, pit_hi: false, port61: 0, pit_start: 0, apic: [0; 0x40], apic_start: 0,
            gcs: 0x20, tco: [0; 16], tco_start: 0, smi_en: 0, cmos: 0, nic,
        }
    }

    // ---------------- time ----------------

    #[inline(always)]
    pub fn tsc_at(&self, icount: u64) -> u64 {
        self.tsc_base + (icount - self.icount0) * self.ticks_per_instr
    }

    /// Move the clock forward (never back) and optionally change how fast instructions advance it.
    pub fn set_time(&mut self, icount: u64, tsc: u64, ticks_per_instr: u64) {
        self.tsc_base = self.tsc_at(icount).max(tsc);
        self.icount0 = icount;
        self.ticks_per_instr = ticks_per_instr;
    }

    /// RDTSC as the program sees it. The kernel seeds its random generator from timing jitter and refuses to start
    /// without any; an emulated clock has none, so every read moves the clock by 0..=255 ticks of host randomness
    /// (crypto.getRandomValues in the browser).
    pub fn rdtsc(&mut self, icount: u64) -> u64 {
        if self.noise_at == self.noise.len() {
            (self.random)(&mut self.noise);
            self.noise_at = 0;
        }
        self.tsc_base += self.noise[self.noise_at] as u64;
        self.noise_at += 1;
        self.clock_spins = if self.clock_just_read(icount) { self.clock_spins + 1 } else { 0 };
        self.clock_read = icount;
        self.tsc_at(icount)
    }

    fn clock_just_read(&self, icount: u64) -> bool {
        icount - self.clock_read < 4000 // measured: up to 2000 while it waits, millions while it draws
    }

    /// Is the program just reading the clock over and over? The kernel does so between two frames.
    pub fn waiting(&self, icount: u64) -> bool {
        self.clock_spins > 3 && self.clock_just_read(icount)
    }

    /// TSC value at which the armed, unmasked APIC timer fires.
    pub fn timer_deadline(&self) -> Option<u64> {
        let (lvt, init) = (self.apic[0x32], self.apic[0x38]);
        (init != 0 && lvt & 1 << 16 == 0).then(|| self.apic_start + init as u64 * TSC_PER_MS / APIC_PER_MS)
    }

    pub fn timer_vector(&self) -> u8 {
        self.apic[0x32] as u8
    }

    // ---------------- keyboard and mouse input from the host ----------------

    pub fn key(&mut self, scancode: u8) {
        if self.kbd_cmd & 0x10 == 0 && self.queue.len() < 256 {
            self.queue.push_back((scancode, false));
        }
    }

    /// Relative motion (y up) with the buttons held: bit 0 left, 1 right, 2 middle. False = the guest is not listening.
    pub fn mouse(&mut self, mut dx: i32, mut dy: i32, buttons: u8) -> bool {
        if !self.mouse_on || self.kbd_cmd & 0x20 != 0 || self.queue.len() > 100 {
            return false;
        }
        loop {
            let (x, y) = (dx.clamp(-255, 255), dy.clamp(-255, 255));
            (dx, dy) = (dx - x, dy - y);
            let b0 = 8 | buttons & 7 | (x < 0) as u8 * 0x10 | (y < 0) as u8 * 0x20;
            for b in [b0, x as u8, y as u8] {
                self.queue.push_back((b, true));
            }
            if self.mouse_id == 3 {
                self.queue.push_back((0, true));
            }
            if dx == 0 && dy == 0 {
                return true;
            }
        }
    }

    fn mouse_cmd(&mut self, v: u8) {
        let mut reply = vec![0xFA];
        if self.mouse_rate_next {
            self.mouse_rate_next = false;
            self.mouse_rates = [self.mouse_rates[1], self.mouse_rates[2], v];
            if self.mouse_rates == [200, 100, 80] {
                self.mouse_id = 3;
            }
        } else {
            match v {
                0xFF => {
                    (self.mouse_on, self.mouse_id) = (false, 0);
                    reply.extend([0xAA, 0x00]);
                }
                0xF6 | 0xF5 => self.mouse_on = false,
                0xF4 => self.mouse_on = true,
                0xF3 => self.mouse_rate_next = true,
                0xF2 => reply.push(self.mouse_id),
                _ => {}
            }
        }
        self.queue.extend(reply.into_iter().map(|b| (b, true)));
    }

    // ---------------- port I/O ----------------

    fn pci(&mut self) -> Option<&mut [u32; 64]> {
        match self.pci_addr >> 8 & 0x7F_FFFF {
            0x0008 => Some(&mut self.vga),     // 00:01.0
            0x0010 => Some(&mut self.nic_cfg), // 00:02.0
            0x00F8 => Some(&mut self.lpc),     // 00:1f.0
            _ => None,
        }
    }

    pub fn io_in(&mut self, port: u16, sz: u8, tsc: u64) -> u32 {
        match port {
            0xCF8 => self.pci_addr,
            0xCFC..=0xCFF => {
                let off = (self.pci_addr & 0xFC) as usize / 4;
                self.pci().map_or(0xFFFF_FFFF, |c| c[off]) >> (8 * (port & 3))
            }
            0x60 => self.queue.pop_front().map_or(0, |b| b.0) as u32,
            0x64 => 0x14 | self.queue.front().map_or(0, |b| 1 | (b.1 as u32) << 5),
            0x61 => {
                let up = self.port61 & 1 != 0 && tsc - self.pit_start >= self.pit_count as u64 * TSC_PER_MS * 1000 / 1_193_182;
                self.port61 as u32 & 0xF | (up as u32) << 5
            }
            0x71 => self.cmos_read() as u32,
            0x3FD => 0x60, // COM1: always ready to send
            0x3DA | 0x3C1 => 0,
            0x1CF => self.vbe[self.vbe_index as usize & 15] as u32,
            _ if port == PMBASE + 8 => (tsc as u128 * 3_579_545 / (TSC_PER_MS as u128 * 1000)) as u32 & 0xFF_FFFF,
            _ if port == PMBASE + 0x30 => self.smi_en,
            _ if port == TCO => {
                // counts down every 0.6 s. Never resets the machine: a page in a background tab would look like a hang
                let ticks = (tsc - self.tco_start) / (TSC_PER_MS * 600);
                (self.tco[9] & 0x3FF).saturating_sub(ticks as u16) as u32
            }
            _ if (TCO..TCO + 32).contains(&port) => self.tco[(port - TCO) as usize / 2] as u32,
            _ => {
                self.note('i', port as u64);
                [0xFF, 0xFFFF, 0xFFFF_FFFF][sz as usize & 3]
            }
        }
    }

    pub fn io_out(&mut self, port: u16, sz: u8, v: u32, tsc: u64) {
        match port {
            0xCF8 => self.pci_addr = v,
            0xCFC if sz == 2 => {
                let off = (self.pci_addr & 0xFC) as usize / 4;
                if off == 1 {
                    if let Some(c) = self.pci() {
                        c[1] = v & 0xFFFF;
                    }
                }
            }
            0xCF9 => self.reset |= v & 4 != 0,
            0x60 => match std::mem::take(&mut self.pending) {
                0x60 => self.kbd_cmd = v as u8,
                0xD4 => self.mouse_cmd(v as u8),
                _ => {}
            },
            0x64 => match v as u8 {
                0xAD => self.kbd_cmd |= 0x10,
                0xAE => self.kbd_cmd &= !0x10,
                0xA7 => self.kbd_cmd |= 0x20,
                0xA8 => self.kbd_cmd &= !0x20,
                0x20 => self.queue.push_back((self.kbd_cmd, false)),
                c @ (0x60 | 0xD4) => self.pending = c,
                _ => {}
            },
            0x61 => {
                if v & 1 != 0 && self.port61 & 1 == 0 {
                    self.pit_start = tsc;
                }
                self.port61 = v as u8;
            }
            0x43 => self.pit_hi = false,
            0x42 => {
                self.pit_count = if self.pit_hi { self.pit_count & 0xFF | (v as u16) << 8 } else { self.pit_count & 0xFF00 | v as u16 & 0xFF };
                self.pit_hi = !self.pit_hi;
                self.pit_start = tsc;
            }
            0x70 => self.cmos = v as u8 & 0x7F,
            0x3F8 => self.serial.push(v as u8),
            0x1CE => self.vbe_index = v as u16,
            0x1CF => self.vbe[self.vbe_index as usize & 15] = v as u16,
            0x3F9..=0x3FF | 0x3C0..=0x3DF | 0x21 | 0xA1 => {}
            _ if port == PMBASE + 0x30 => self.smi_en = v,
            _ if port == TCO => self.tco_start = tsc,
            _ if port == TCO + 4 || port == TCO + 6 => self.tco[(port - TCO) as usize / 2] &= !(v as u16),
            _ if (TCO..TCO + 32).contains(&port) => self.tco[(port - TCO) as usize / 2] = v as u16,
            _ => self.note('o', port as u64),
        }
    }

    pub fn screen_on(&self) -> bool {
        self.vbe[4] & 1 != 0
    }

    fn cmos_read(&self) -> u8 {
        let t = self.rtc;
        let days = t / 86400;
        // civil from days (Howard Hinnant)
        let z = days + 719_468;
        let (era, doe) = (z / 146_097, z % 146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
        let y = yoe + era * 400 + (m <= 2) as u64;
        (match self.cmos {
            0x00 => t % 60,
            0x02 => t / 60 % 60,
            0x04 => t / 3600 % 24,
            0x07 => d,
            0x08 => m,
            0x09 => y % 100,
            0x0B => 0x06, // binary, 24 hour
            _ => 0,
        }) as u8
    }

    // ---------------- memory-mapped devices ----------------

    #[cold]
    pub fn mmio_rd(&mut self, a: u64, _sz: u8, tsc: u64) -> u64 {
        match a {
            _ if a == APIC + 0x390 => {
                let gone = (tsc - self.apic_start) * APIC_PER_MS / TSC_PER_MS;
                (self.apic[0x38] as u64).saturating_sub(gone)
            }
            _ if a >= APIC && a < APIC + 0x400 => self.apic[(a - APIC) as usize >> 4] as u64,
            _ if a == RCBA + 0x3410 => self.gcs as u64,
            _ if a >= NIC && a < NIC + 0x100 => {
                let o = (a - NIC) as usize;
                let mut b = [0u8; 8];
                let n = (256 - o).min(8);
                b[..n].copy_from_slice(&self.nic[o..o + n]);
                u64::from_le_bytes(b)
            }
            _ => {
                self.note('r', a);
                u64::MAX
            }
        }
    }

    #[cold]
    pub fn mmio_wr(&mut self, a: u64, sz: u8, v: u64, tsc: u64) {
        match a {
            _ if a >= APIC && a < APIC + 0x400 => {
                self.apic[(a - APIC) as usize >> 4] = v as u32;
                if a == APIC + 0x380 {
                    self.apic_start = tsc;
                }
            }
            _ if a == RCBA + 0x3410 => self.gcs = v as u32,
            _ if a >= NIC && a < NIC + 0x100 => {
                let o = (a - NIC) as usize;
                let n = (1usize << sz).min(256 - o);
                self.nic[o..o + n].copy_from_slice(&v.to_le_bytes()[..n]);
                match o {
                    0x37 => self.nic[0x37] &= !0x10, // reset completes at once
                    0xD9 => self.transmit(),
                    _ => {}
                }
            }
            _ => self.note('w', a),
        }
    }

    /// The driver keeps one descriptor: take the frame, drop it, hand the descriptor back. The kernel says "offline".
    fn transmit(&mut self) {
        let d = u32::from_le_bytes(self.nic[0x20..0x24].try_into().unwrap()) as usize;
        if let Some(b) = self.ram.get_mut(d + 3) {
            *b &= 0x7F; // clear OWN
        }
        self.nic[0xD9] = 0;
    }

    fn note(&mut self, kind: char, at: u64) {
        if self.unknown.len() < 64 && !self.unknown.contains(&(kind, at)) {
            self.unknown.push((kind, at));
        }
    }
}
