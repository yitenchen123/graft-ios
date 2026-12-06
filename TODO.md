# TODO

按「挡住启动」→「挡住安卓应用」→「工程化」排序。每一条都写清楚**为什么**挡、**怎么验证**，
避免下次接着猜。

## 本轮结论：scudo 那一关过了，卡点移到 libc++ 的同步原语

`/system/bin/init` 从 **20,120 步** 推进到 **20,000,000 步**（约 1000 倍），
两个真 bug 修完就不再撞 `libc.so+0x64360`：

| 指令 | 症状 | 影响 |
|---|---|---|
| `shrn` | lane 数按**目标**位宽算，`shrn v6.2s, v6.2d` 只处理 1 个 lane | scudo 的向量化紧凑指针循环每两个元素写一个 0，`ToArray` 全是垃圾 |
| `swp` | 存入的是 `Rt`（输出寄存器）而不是 `Rs`（输入寄存器） | 原子交换写成 0，`call_once` / 引用计数全部失效 |

`swp` 还有第二处错误：分支里写了一次，通用写回又用旧值覆盖一次，等于什么都没做。

### 现在的卡点

```
futex(uaddr=0x10403688, op=0x89 /*WAIT_BITSET|PRIVATE*/, val=0, timeout=?)
```

- `0x10403688` 在 **libc++ 的 BSS**（`libc++.so` 加载于 `0x102e0000..0x1040a6c8`），
  内容是 `{u32: 0, u32: 1}`；`+4` 那个字被 `__aarch64_ldadd4_relax` 反复 +1/-1（引用计数）。
- 该地址**从未被写过**（`GRAFT_WATCH` 只看到 `+4` 的 `ldadd`），所以它一直是 0。
- 调用者是 `pthread_cond_*wait`（`op` 带 `WAIT_BITSET`），等待一个永远不会到来的 signal。
- 20M 步里 98,354 次 futex，全部是这一个地址。

判断：init 在用 libc++ 的 `std::condition_variable` 等一个由**另一个线程/进程**完成的事件。
当前模拟器只有单线程，`clone` 一次都没被调用过，所以这个 signal 不可能发生。

下一步（按顺序）：

1. 确认 `0x10403688` 对应 libc++ 的哪个对象。用 `.rela.dyn` 里指向 `0x123688`
   的 `R_AARCH64_RELATIVE` 反查宿主符号（`readelf -r libc++.so | grep 123688`）。
2. 若是 `std::__1::__assoc_sub_state`（`std::future` 内部），找出 init 里哪一处
   创建了 future；这通常意味着它想 `std::async` 一个任务。
3. 若是 locale 的 mutex（`x7` 寄存器里出现过 `"C.UTF-8"`），检查
   `pthread_mutex_lock` 的 owner 字段是否真的被 `cas` 写进去了。
4. 判据：init 越过 20M 步、出现 `openat`（读 `/system/etc/init/hw/init.rc`）或
   `write`（输出日志）。

## P1 — 会「静默错」的 SIMD 缺口（差分器测出来的）

这些编码解到了别的指令组、**返回 0 而不是报错**，等于悄悄清零数据：

- `ushll` / `ushll2` / `ushl`（67 条编码）—— 长移位，bionic 的向量化 memcpy/strlen 会用
- `addp` / `uaddlp` / `uaddlv` / `saddlv`
- `tbl` / `tbx`
- `cmlt` / `cmle`（zero 形式）
- `umin` / `umax`（部分 size）

判据：`tools/isa/insn_diff.py` 对这批编码不再报分歧。

## P2 — 跑得起来之后才会碰到的

- 线程：`clone` / `clone3`、TLS 切换、futex 真正阻塞与唤醒（现在只是立即返回）
- 信号：`rt_sigaction` / `rt_sigprocmask` / `tgkill`
- 文件系统：`openat` / `read` / `stat` 对 `/system`、`/proc`、`/dev` 的语义
- SELinux：init 会读 `/sys/fs/selinux`，没有就降级为 permissive
- property service：`/dev/__properties__`

## P3 — 工程化

- CI 里跑 `insn_diff`（抽样 2000 条）作为回归门禁
- `boot_image` 的 `--trace` / `--snapshot` 参数化，替代一堆 `GRAFT_*` 环境变量
- 把 `boot_image` 拆成 `graft-boot` 子命令

## 调试工具（本轮新增）

| 变量 | 作用 |
|---|---|
| `GRAFT_PEEK=<pc>:<r\|->:<off\|addr>:<count>` | 命中 `pc` 时按 u32 dump 内存；第二段写 `r19` 表示以 x19 为基址 |
| `GRAFT_BREAK=<pc>` + `GRAFT_BREAK_X0=<val>` | 条件断点：只在 `x0` 也匹配时停，用来从上百万次相同 syscall 里挑一次 |
| `GRAFT_BT=<pc>` | 命中时打印 sp、栈顶 16 个字和 `x29` 帧链 |
| `GRAFT_WATCH_LO/HI` | 监视一段地址的每一次写入（含 pc） |
| `GRAFT_TRACE_SYS` | 打印每个 syscall 的参数、pc、lr、返回值 |
