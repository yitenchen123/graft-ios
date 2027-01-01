use graft_core::interp::{decode, Vm};
use graft_core::mem::{Memory, Prot};
fn main() {
    use std::io::{BufRead, BufReader};
    let f = BufReader::new(std::io::stdin());
    let mut it = f.lines().map(|l| l.unwrap());
    let word: u32 = u32::from_str_radix(&it.next().unwrap(), 16).unwrap();
    let mut vm = Vm::new();
    // guest code page at 0x10000
    vm.mem.map_with_prot(0x10000, word.to_le_bytes().to_vec(), Prot::RWX).unwrap();
    // Deterministic 64KiB data page for load/store golden tests.
    let data: Vec<u8> = (0..65536u32).map(|i| ((i.wrapping_mul(37).wrapping_add(11)) & 0xff) as u8).collect();
    vm.mem.map_with_prot(0x3000000, data, Prot::RW).unwrap();
    for i in 0..31 {
        let v: u64 = u64::from_str_radix(&it.next().unwrap(), 16).unwrap();
        vm.cpu.x[i] = v;
    }
    for i in 0..32 {
        let lo: u64 = u64::from_str_radix(&it.next().unwrap(), 16).unwrap();
        let hi: u64 = u64::from_str_radix(&it.next().unwrap(), 16).unwrap();
        vm.cpu.q[i] = ((hi as u128) << 64) | (lo as u128);
    }
    let nzcv: u32 = u32::from_str_radix(&it.next().unwrap(), 16).unwrap();
    vm.cpu.n = nzcv & 8 != 0;
    vm.cpu.z = nzcv & 4 != 0;
    vm.cpu.c = nzcv & 2 != 0;
    vm.cpu.v = nzcv & 1 != 0;
    let dec = decode(word);
    if let Ok(insn) = dec {
        let e = vm.exec_one(insn, 0x10000);
        if e.is_err() { eprintln!("exec err: {:?}", e); }
    } else {
        eprintln!("decode err: {:?}", dec.err());
    }
    for i in 0..31 { println!("{:016x}", vm.cpu.x[i]); }
    for i in 0..32 {
        println!("{:016x}{:016x}", (vm.cpu.q[i] >> 64) as u64, vm.cpu.q[i] as u64);
    }
    let nz = (vm.cpu.n as u32)<<3 | (vm.cpu.z as u32)<<2 | (vm.cpu.c as u32)<<1 | (vm.cpu.v as u32);
    println!("{:x}", nz);
}
