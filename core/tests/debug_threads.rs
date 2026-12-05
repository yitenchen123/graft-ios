use graft_core::loader;

#[test]
fn debug_threads() {
    let elf = include_bytes!("fixtures/probe_threads.elf");
    let mut vm = loader::load(elf).expect("ELF load");
    match vm.run(200_000) {
        Ok(()) => println!("exited {:?}", vm.exited),
        Err(e) => println!("err {e:?}"),
    }
    println!("output: {:?}", String::from_utf8_lossy(&vm.output));
    println!("threads parked: {}", vm.threads.len());
    for t in &vm.threads {
        println!(
            "  tid={} state={:?} pc={:#x} sp={:#x} wait_addr={:#x} wait_fd={}",
            t.tid, t.state, t.cpu.pc, t.cpu.sp, t.wait_addr, t.wait_fd
        );
    }
    println!("current tid={} pc={:#x} sp={:#x}", vm.current_tid, vm.cpu.pc, vm.cpu.sp);
}
