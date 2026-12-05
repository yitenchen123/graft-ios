//! End-to-end SIMD checks driven by the exact code bionic's `__strrchr` uses:
//! `dup`, `movi`, `ld1`, `cmeq #0`, `cmeq reg`, `bit`, `shrn`, `fmov`.

use graft_core::interp::{InterpError, Vm};
use graft_core::mem::Prot;

fn run(words: &[u32], setup: impl FnOnce(&mut Vm)) -> Vm {
    let mut vm = Vm::new();
    vm.mem.map_zeroed(0x40_0000, 0x1000, Prot::RWX).unwrap();
    let mut bytes = Vec::new();
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    vm.mem.write(0x40_0000, &bytes).unwrap();
    vm.cpu.pc = 0x40_0000;
    vm.cpu.sp = 0x40_0f00;
    setup(&mut vm);
    match vm.run(10_000) {
        Ok(()) | Err(InterpError::StepLimit) => {}
        Err(e) => panic!("guest stopped: {:?}", e),
    }
    vm
}

#[test]
fn load_and_dup() {
    let vm = run(&[0x4c407041, 0x9e660023, 0x14000000], |vm| {
        vm.mem.map_zeroed(0x50_0000, 0x1000, Prot::RW).unwrap();
        vm.mem.write(0x50_0000, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]).unwrap();
        vm.cpu.x[2] = 0x50_0000;
    });
    assert_eq!(vm.cpu.x[3], 0x0807_0605_0403_0201);

    let vm = run(&[0x4e010c20, 0x9e660003, 0x14000000], |vm| {
        vm.cpu.x[1] = 0x2f;
    });
    assert_eq!(vm.cpu.x[3], 0x2f2f_2f2f_2f2f_2f2f);
}

#[test]
fn cmeq_zero_only() {
    let vm = run(&[0x4e209822, 0x9e660043, 0x14000000], |vm| {
        vm.cpu.q[1] = 0x0000_0000_0000_0000 | (0x1122_3344_5566_7788u128 << 64);
    });
    assert_eq!(vm.cpu.x[3], u64::MAX);
}

#[test]
fn shrn_only() {
    // q2 lanes: lane0..6 = 0xffff, lane7 = 0x0074
    let mut q2: u128 = 0;
    for i in 0..7 {
        q2 |= 0xffffu128 << (i * 16);
    }
    q2 |= 0x0074u128 << 112;
    let vm = run(&[0x0f0c8445, 0x9e6600a3, 0x14000000], |vm| vm.cpu.q[2] = q2);
    assert_eq!(vm.cpu.x[3], 0x07ff_ffff_ffff_ffff, "got {:#x}", vm.cpu.x[3]);
}

#[test]
fn cmeq_zero_from_memory() {
    let vm = run(&[0x4c407041, 0x4e209822, 0x9e660043, 0x14000000], |vm| {
        vm.mem.map_zeroed(0x50_0000, 0x1000, Prot::RW).unwrap();
        vm.mem.write(0x50_000a, b"graft\0").unwrap();
        vm.cpu.x[2] = 0x50_0000;
    });
    assert_eq!(vm.cpu.x[3], u64::MAX, "got {:#x}", vm.cpu.x[3]);
}

#[test]
fn bit_only() {
    // bit v2.16b, v3.16b, v4.16b: take Vn(v3=0) where Vm(v4=0x33) is 1,
    // keep Vd(v2=all ones) elsewhere => ~0x33 per byte.
    let vm = run(&[0x6ea41c62, 0x9e660043, 0x14000000], |vm| {
        vm.cpu.q[2] = u128::MAX;
        vm.cpu.q[3] = 0;
        vm.cpu.q[4] = u128::from_le_bytes([0x33; 16]);
    });
    assert_eq!(vm.cpu.x[3], 0xcccc_cccc_cccc_cccc, "got {:#x}", vm.cpu.x[3]);
}

#[test]
fn pipeline_pre_shrn() {
    let words = [
        0x4e010c20, // dup  v0.16b, w1
        0x4f01e664, // movi v4.16b, #0x33
        0x4c407041, // ld1  {v1.16b}, [x2]
        0x4e209822, // cmeq v2.16b, v1.16b, #0
        0x6e208c23, // cmeq v3.16b, v1.16b, v0.16b
        0x6ea41c62, // bit  v2.16b, v3.16b, v4.16b
        0x9e660043, // fmov x3, d2
        0x14000000,
    ];
    let vm = run(&words, |vm| {
        vm.mem.map_zeroed(0x50_0000, 0x1000, Prot::RW).unwrap();
        vm.mem.write(0x50_000a, b"graft\0").unwrap();
        vm.cpu.x[1] = b'/' as u64;
        vm.cpu.x[2] = 0x50_0000;
    });
    assert_eq!(vm.cpu.x[3], 0xcccc_cccc_cccc_cccc, "got {:#x}", vm.cpu.x[3]);
}

#[test]
fn pipeline_v1_and_v3() {
    let prefix = [0x4e010c20u32, 0x4f01e664, 0x4c407041];
    let mut v1_test = prefix.to_vec();
    v1_test.extend_from_slice(&[0x9e660023, 0x14000000]); // fmov x3, d1
    let vm = run(&v1_test, |vm| {
        vm.mem.map_zeroed(0x50_0000, 0x1000, Prot::RW).unwrap();
        vm.mem.write(0x50_0000, b"graft\0").unwrap();
        vm.cpu.x[1] = b'/' as u64;
        vm.cpu.x[2] = 0x50_0000;
    });
    assert_eq!(vm.cpu.x[3], 0x0000_0074_6661_7267, "v1 low {:#x}", vm.cpu.x[3]);

    let mut v3_test = prefix.to_vec();
    v3_test.extend_from_slice(&[0x6e208c23, 0x14000000]); // cmeq v3
    let vm = run(&v3_test, |vm| {
        vm.mem.map_zeroed(0x50_0000, 0x1000, Prot::RW).unwrap();
        vm.mem.write(0x50_000a, b"graft\0").unwrap();
        vm.cpu.x[1] = b'/' as u64;
        vm.cpu.x[2] = 0x50_0000;
    });
    assert_eq!(vm.cpu.q[0], 0x2f2f_2f2f_2f2f_2f2f_2f2f_2f2f_2f2f_2f2fu128);
    assert_eq!(
        vm.cpu.q[1],
        0x0074_6661_7267_0000_0000_0000_0000_0000u128,
        "v1 {:#x}",
        vm.cpu.q[1]
    );
    for i in 0..6 {
        println!("q[{}]={:#034x}", i, vm.cpu.q[i]);
    }
    assert_eq!(vm.cpu.q[3], 0, "v3 {:#x}", vm.cpu.q[3]);
}

#[test]
fn strrchr_zero_detection_pipeline() {
    let words = [
        0x4e010c20, // dup  v0.16b, w1
        0x4f01e664, // movi v4.16b, #0x33
        0x4c407041, // ld1  {v1.16b}, [x2]
        0x4e209822, // cmeq v2.16b, v1.16b, #0
        0x6e208c23, // cmeq v3.16b, v1.16b, v0.16b
        0x6ea41c62, // bit  v2.16b, v3.16b, v4.16b
        0x0f0c8445, // shrn v5.8b, v2.8h, #4
        0x9e6600a3, // fmov x3, d5
        0x14000000, // b .
    ];
    let vm = run(&words, |vm| {
        vm.mem.map_zeroed(0x50_0000, 0x1000, Prot::RW).unwrap();
        // "graft\0" ending at the last byte of the 16-byte block.
        vm.mem.write(0x50_000a, b"graft\0").unwrap();
        vm.cpu.x[1] = b'/' as u64;
        vm.cpu.x[2] = 0x50_0000;
    });
    // NUL at the last byte becomes bit-pair 0b11 in lane 7 / byte 15.
    assert_eq!(vm.cpu.x[3], 0xc0_0000_cccc_cccc_ccu64, "x3={:#x}", vm.cpu.x[3]);
}

#[test]
fn movi_byte_splat() {
    let vm = run(&[0x4f07e7e0, 0x14000000], |_| {}); // movi v0.16b, #0xff
    assert_eq!(vm.cpu.q[0], u128::MAX);
}

#[test]
fn movi_scalar_zero() {
    // `movi d0, #0` (Q=0, op=1, cmode=0xe) must be accepted and zero low 64.
    let vm = run(&[0x2f00e400, 0x14000000], |vm| vm.cpu.q[0] = u128::MAX);
    assert_eq!(vm.cpu.q[0], u64::MAX as u128);
}

#[test]
fn narrow_and_shift_narrow() {
    // xtn v0.8b, v1.8h ; shrn v2.8b, v1.8h, #4
    let vm = run(&[0x0e212820, 0x0f0c8422, 0x14000000], |vm| {
        vm.cpu.q[1] = 0x0078_0056_0034_0012u128 | (0x00f0_00de_00bc_009a_u128 << 64);
    });
    assert_eq!(vm.cpu.q[0] as u64, 0xf0de_bc9a_7856_3412);
    assert_eq!(vm.cpu.q[2] as u64, 0x0f0d_0b09_0705_0301);
}
