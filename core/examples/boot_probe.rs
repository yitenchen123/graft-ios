//! Load and step a guest ELF, reporting where it stopped.
//!
//! Usage: `cargo run --release --example boot_probe -- <elf> [max_steps]`

use std::collections::VecDeque;

use graft_core::interp::InterpError;
use graft_core::loader;

fn main() {
    let path = std::env::args().nth(1).expect("usage: boot_probe <elf> [max_steps]");
    let limit: u64 = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(5_000_000);
    let bytes = std::fs::read(&path).expect("read ELF");
    let mut vm = loader::load(&bytes).expect("load ELF");
    vm.trace = true;

    let mut ring: VecDeque<u64> = VecDeque::new();
    let mut err = None;
    let mut last_report = 0u64;
    while vm.steps < limit {
        if vm.steps - last_report >= 200_000 {
            last_report = vm.steps;
            eprintln!(
                "progress step={} pc={:#x} out={} threads={}",
                vm.steps,
                vm.cpu.pc,
                vm.output.len(),
                vm.thread_count()
            );
        }
        match vm.run(1) {
            Ok(()) => break,
            Err(InterpError::StepLimit) => {
                ring.push_back(vm.cpu.pc);
                if ring.len() > 192 {
                    ring.pop_front();
                }
            }
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }

    match &err {
        Some(e) => println!("stopped: {:?}", e),
        None => println!("ok exited={:?}", vm.exited),
    }
    let c = &vm.cpu;
    println!(
        "pc={:#x} sp={:#x} lr={:#x} x0={:#x} x1={:#x} x2={:#x} steps={}",
        c.pc, c.sp, c.x[30], c.x[0], c.x[1], c.x[2], vm.steps
    );
    println!("out={:?}", String::from_utf8_lossy(&vm.output));
    if err.is_some() {
        for i in 0..31 {
            print!("x{}={:#x} ", i, c.x[i]);
            if i % 6 == 5 {
                println!();
            }
        }
        println!();
        println!("x23 target: {:?}", read_cstr(&vm, c.x[23]));
        println!("sp+0x60: {:?}", read_cstr(&vm, c.sp.wrapping_add(0x60)));
        dump(&vm, "va_list", c.x[25], 4);
        let gr_top = read_u64(&vm, c.x[25].wrapping_add(8));
        if let Some(g) = gr_top {
            println!("gr_top={:#x}", g);
            dump(&vm, "gr_top-0x40", g.wrapping_sub(0x40), 12);
        }
        dump(&vm, "sp", c.sp, 8);
        let progname = read_u64(&vm, 0x269c38);
        println!("__progname={:?} str={:?}", progname, progname.and_then(|p| read_cstr(&vm, p)));
        println!("cpu.tls={:#x}", vm.cpu.tls);
        dump(&vm, "tls", vm.cpu.tls, 12);
        dump(&vm, "auxv-stack", 0x7fffffefff00, 32);
        let mut fp = c.x[29];
        for i in 0..10 {
            let next = read_u64(&vm, fp);
            let ret = read_u64(&vm, fp.wrapping_add(8));
            println!("frame[{}] fp={:#x} next={:?} ret={:?}", i, fp, next, ret.map(|v| format!("{:#x}", v)));
            match next {
                Some(n) if n > fp => fp = n,
                _ => break,
            }
        }
        let pcs: Vec<String> = ring.iter().map(|p| format!("{:#x}", p)).collect();
        println!("recent pc: {}", pcs.join(" "));
        for (nr, args) in vm.syscall_log.iter().rev().take(24).collect::<Vec<_>>().into_iter().rev() {
            println!(
                "sys nr={:#x} x0={:#x} x1={:#x} x2={:#x} x3={:#x} x4={:#x} x5={:#x}",
                nr, args[0], args[1], args[2], args[3], args[4], args[5]
            );
        }
    }
}

fn read_u64(vm: &graft_core::interp::Vm, addr: u64) -> Option<u64> {
    let b = vm.mem.read(addr, 8).ok()?;
    Some(u64::from_le_bytes(b[..8].try_into().unwrap()))
}

fn dump(vm: &graft_core::interp::Vm, label: &str, addr: u64, n: usize) {
    print!("{} @{:#x}:", label, addr);
    for i in 0..n {
        match read_u64(vm, addr + (i as u64) * 8) {
            Some(v) => print!(" {:#x}", v),
            None => {
                print!(" ??");
            }
        }
    }
    println!();
}

fn read_cstr(vm: &graft_core::interp::Vm, addr: u64) -> Option<String> {    let mut out = Vec::new();
    for i in 0..64 {
        let b = vm.mem.read(addr + i, 1).ok()?[0];
        if b == 0 {
            return Some(String::from_utf8_lossy(&out).to_string());
        }
        out.push(b);
    }
    Some(String::from_utf8_lossy(&out).to_string())
}
