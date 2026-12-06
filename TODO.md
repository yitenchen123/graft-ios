# TODO

按「挡住启动」→「挡住安卓应用」→「工程化」排序。每一条都写清楚**为什么**挡、**怎么验证**，
避免下次接着猜。

## 本轮结论：Logical (immediate) 的 Rn=31 当成 SP，制造出 2^52 字节的 malloc

`bad_alloc` 卡点定位和修复完成。init 从 **81,352 步**（`std::bad_alloc` 退出）
推进到 **200,000 步无退出**，中途持续做真实工作：读 SELinux 策略、
`write` 到 `/proc/1/oom_score_adj`、创建 `/dev/.booting`、周期性 mmap。

### 根因（一条指令、一个寄存器）

libc++ 的 vector 去分配一个容量计算错误的数组，`malloc(0x2ffffff6d00030)` 失败。
用 `GRAFT_TRACE_OUT` 全量 trace + capstone 反汇编定位到 libbase.so+0x19638：

```
0x100195c4  b201f3e9  mov x9, #0xaaaaaaaaaaaaaaaa   ; orr x9, xzr, #imm  (Rn=31)
0x10019638  d37df100  lsl x0, x8, #3                 ; x0 = 坏值 << 3 = 巨大 size
```

`b201f3e9` 是 **Logical (immediate)**（objdump 别名 `mov x9, #imm`），
`Rn=31`。ARM 规范里这条指令的 31 表示 **XZR（常量 0）**，但解释器用了
`read_reg()`（把 31 当 **SP**）。于是算出 `SP | mask =
0x7fffffeff130 | 0xaaaa... = 0xaaaaffffffefefea`，这个坏"魔法数"进了
`asr`/`mul` 除法链，最终 `lsl #3` 变成 `0x2ffffff6d00030`。

**修复**：`Insn::LogicalImm` 执行时改用 `read_xzr()`。注意
**Add/Sub (immediate) 的 Rn=31 确实是 SP**，必须留在 `read_reg()`——两类指令语义不同。

判据已验证：
- 回归测试 `logical_immediate_rn31_is_xzr_not_sp`（置 SP 非零，断言 x9 == 纯 mask）通过。
- `tools/isa/insn_diff.py` 对 `b201f3e9` 差分 0 分歧；1440 条合法/非法混合编码中
  360 条是 Unicorn 自身拒绝的非法编码，其余全部一致。
- 全量 `cargo test --release`：163+10 全绿。

### 现在的卡点（非阻塞）

`0x10018cf4..0x10018d2c`（libbase.so）是高频热循环——`std::string` 拼接 +
TLS（`mrs tpidr_el0`），每次 scudo mmap 后被调用记录日志。**程序仍在推进**
（mmap 地址持续增长、SELinux/property 文件陆续被读），不是死循环。
下一步应继续加大 step 预算，观察是否出现 `openat /system/etc/init/hw/init.rc`
或 property service 初始化；真正的下一堵墙大概率是 P2 的单线程 futex。

### 历史卡点（已修复，留档）

- `shrn` lane 数按目标位宽算 → scudo 紧凑指针数组写 0，init 卡在 20,120 步。
- `swp` 存入 Rt 而非 Rs、且通用写回覆盖 → `call_once`/引用计数失效，20,000,000 步墙。
- `LDAR/STLR` 被误解码成 exclusive → release store 丢失，libc++ facet id 未发布。
- TLSDESC resolver 返回地址而非 offset → `__cxa_throw` 解引用异常。
- init 默认 argv 触发 `"Second-stage init requires an argument"` → 加 `GRAFT_ARGV`。
- SELinux vendor version 缺失导致 reboot → 注入合成 vendor/proc 文件。
- logd 不可见 → 实现 `socket`/`connect`/`writev` 解码 `logger_entry`。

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
