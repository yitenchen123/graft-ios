# TODO

按「挡住启动」→「挡住安卓应用」→「工程化」排序。每一条都写清楚**为什么**挡、**怎么验证**，
避免下次接着猜。

## P0 — 当前唯一卡点：scudo batch class 的块被重复分配

`/system/bin/init` 稳定停在 **20,120 条指令 / `libc.so+0x64360`**
（`SizeClassAllocator64::popBlocksImpl` 的 `ldrh w8,[x22,#8]`，`x22 = 0x2d00000096`）。

已确认的事实：

- `RegionInfo` 布局（实测，非源码推断）：`+0x10 RegionBeg`、`+0x18 RandState`、
  `+0x20 BlockList.Size`、`+0x28 First`、`+0x30 Last`、`+0x38 Popped`、`+0x40 Pushed`、
  `+0x48 MemMap.Base`、`+0x50 Capacity`、`+0x58 MappedUser`、`+0x60 AllocatedUser`、
  `+0x80 SmallerBlockReleasePageDelta`，`sizeof = 0xc0`。
- `RegionInfoArray = 0x10507400`（`this = 0x10507300`），初始化时按 `i*0x10000000`
  写 `Base`，`RegionBeg = Base + [0x1000,0x10000)` 的随机偏移 + 写入后整表重排。
- 卡点那个块 `0x2000a0005000` 是 **batch class region 的 `RegionBeg`**，
  它出现在类 1 的 `BlockList.First` 里**是合法的**（BatchGroup 住 batch region、
  链在各尺寸类的 BlockList 上）。
- 毒点：该块 `BG->Batches` 被写成 `Size=4, First=自身`。`First` 指回自己 =
  `CreateGroup()` 两次 `getBatchClassBlock()` 拿到同一块。

下一步（按顺序）：

1. `GRAFT_WATCH_LO=0x2000a0005000 GRAFT_WATCH_HI=0x2000a0005100` 抓该块被
   `CreateGroup` 初始化的次数与 PC（`libc+0x64b00` 一带），确认是「同一块进两次」
   还是「初始化被跳过」。
2. 看 `refill`（libc+0x6415c）与 `drain`（libc+0x64910）：本地缓存
   `PerClass{Count u16, MaxCount u16, Entries[]}` 的出入账是否守恒。
   `popBlocksImpl` 对 batch class 走「取走整个 Batch，PopCount = B->getCount()」这条路径，
   最容易在这里多做或少做一次。
3. 判据：`init` 越过 20,120 条 = 这一关过了。

## P1 — 会「静默错」的指令缺口（比没实现更危险）

差分器测出这些编码**解到了别的指令组、返回 0 而不是报错**，等于悄悄清零数据：

- `ushll` / `ushll2` / `ushl`（67 条编码）——长移位，bionic 的向量化 memcpy/strlen 会用；
- `addp` / `uaddlp` / `addv` / `umin` / `uminp`；
- `tbl` / `tbx`（查表，UTF-8 与 base64 路径）；
- `cmlt #0` / `mvn` 的向量形式；
- 浮点 `fcsel` / `fccmp` / `fnmul` / `scvtf` / `fcvtzs` / `fneg` 的 64 位变体。

做法：用 `tools/isa/insn_diff.py` 逐条对着 Unicorn 改，改一条跑一次，**不要**再靠心算掩码。
真解不出来时返回 `InvalidInstruction`，绝不返回 0。

## P2 — 覆盖到「安卓应用能跑」

- 线程：`clone`/`futex` 已有骨架，但没有真正的多核并行；ART 起 zygote 会立刻要。
- 信号：`rt_sigaction` 目前是 no-op，SIGSEGV/ART 的 suspend 检查点要真投递。
- `/proc`、`/sys`：init 与 `ueventd` 会读一大票；目前只有极少数硬编码。
- binder：`abi/binder.rs` 有雏形，需要 `/dev/binder` ioctl 语义与 mmap 的共享缓冲。
- SELinux：`init` 的 `security_*` 调用要能过，否则第一行就 `avc: denied`。
- 文件系统：EROFS 只读挂载够 init 用，`/data` 要可写。

## P3 — 工程化

- [ ] CI 里加 `cargo test` + `tools/isa/insn_diff.py --limit 2000`（现在只编 App）；
- [ ] `ROADMAP.md` 的每节都要有「对启动的影响：N 条指令」这种可证伪的判据；
- [ ] `tools/isa/insn_diff.py` 支持从**运行中的 trace** 取指令字，
      直接测「这次真的执行到的编码」，而不是全库扫。

## 明确不要做的事

- 不用 qemu / 不用 iSH 解释器 / 不抄 Andarium 的代码（版权与适配都不划算）；
- 不把「占位实现」说成「系统已启动」——现在的状态是 **init 走进 bionic 的 scudo 初始化后停住**，
  离桌面还很远，`README.md` 与 `ROADMAP.md` 里都是这个口径。
