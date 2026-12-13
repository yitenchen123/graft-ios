# TODO

按「挡住启动」→「挡住安卓应用」→「工程化」排序。每一条都写清楚**为什么**挡、**怎么验证**，
避免下次接着猜。

## 本轮结论（最新·2026-12-12）：wait_for_prop 中和 → 首次跑完 early-init + wait_for_coldboot_done

**方法**：`GRAFT_TRACE_SYS=window=BASE|log` 按步数窗口抓 syscall，`GRAFT_POLL_DIAG`/`GRAFT_EPOLL_DIAG` 抓 fd 类型，反汇编 init 定位 LOG 字符串。真机 `real_stage.erofs` 验证。

### 确凿修复：`wait_for_prop` 让 PropertyWaiter 永久阻塞 action queue

**根因**：AOSP `init.cpp` 主循环 `if (!(prop_waiter.MightBeWaiting() || is_exec_service_running())) am.ExecuteOneCommand()`。
init.rc 的 `on late-init` 有 5 条 `wait_for_prop`（`apexd.status=activated`、`keystore.module_hash.sent=true`、
`ro.casefolding.adjusted=1`、`odsign.key.done=1`、`odsign.verification.done=1`）等合成环境永不存在的守护进程设置。
`MightBeWaiting()` 恒 true → `ExecuteOneCommand()` 被跳过 → 主线程卡在 `epoll_pwait(fd, timeout=-1)`。
证据：108M 步后 100% syscall 是 epoll_pwait（fd=epfd，注册 fd 均不 ready），无新 exec/command。

**修复**：init.rc overlay 里把 `wait_for_prop` 行注释掉（纯启动同步点，无副作用），并把 preamble 的
`setprop apexd.status ""` 改成 `activated`。同时在初始 prop_area 预置这些属性值 + `sys.boot_completed=1`。

**验证**：修复前后对比（600M 步 log-only）：
- 修复前：卡在 early-init line 95 `mkdir /dev/boringssl`（command 数 ~60 但停在 early-init 中段）。
- 修复后：跑完**整个 early-init + 所有 import rc**（aconfigd/prng_seeder/kcmdlinemodprobe）+ `wait_for_coldboot_done` builtin。
  这是本项目首次越过 early-init 全部命令、到达 builtin action 阶段。

### 剩余卡点（诚实记录）
- 600M 步耗尽在 scudo 区域 `0xcfa74`，`wait_for_coldboot_done` 之后、`on init`/late-init 之前。
- 若干 exec service `failed: Could not get process context`（SELinux sehandle 未建，需补 selinux 支持）。
- 大量 `Could not set 'X' while loading .prop files`：`__system_property_add` 未实现，PropertySocket 只回 ACK 不写 prop_area。
- 距 zygote/system_server/SurfaceFlinger 仍需：binder Parcel 完整、GPU 栈、真实 property_service。
- 诊断开关均默认关闭：`GRAFT_POLL_DIAG`/`EPOLL_DIAG`/`PROP_DIAG`、`GRAFT_TRACE_SYS=window=N|log`。

## 上一轮结论（2026-12-11 深夜）：补齐进程回收 ABI（zombie/wait4/waitid/SIGCHLD）+ 消除 ueventd 重启风暴

**方法**：`GRAFT_WAIT_DIAG`/`GRAFT_EXEC_DIAG` 精确记录 wait/exec 时序，不盲猜 pc。真机 `real_stage.erofs` 验证。

### 确凿修复 1：fork 子进程退出后无僵尸，exec service 永远无法回收

**根因（时序证据）**：原模型里 fork service 退出时 `address_spaces.remove()` 静默丢弃，`wait4` 恒返回
ECHILD、`waitid` 恒返回 si_pid=0。诊断显示 `waitid(step=92M, zombies=[])` 之后僵尸才在 108M 产生，
而 SIGCHLD signalfd 是永不就绪的空 channel —— init 的 `ReapAnyOutstandingChildren()` 永不触发，
`Service::is_exec_service_running()` 恒 true，主循环 `ExecuteOneCommand()` 永不执行。

**修复**（`core/src/interp.rs` + `abi/syscalls.rs`）：
1. `Vm.zombies: BTreeMap<pid,code>`；`terminate_current` 里 fork 子进程（pid≠1）退出时记僵尸。
2. `wait4` 按 pid 回收僵尸、写 WIFEXITED status 到**正确的 a1**（原实现误写到 a3=rusage）；WNOHANG 无子返回 0。
3. `waitid` 有僵尸时返回真实 si_pid/si_status/si_code，WNOWAIT 为 peek 不消费；无僵尸 si_pid=0。
4. SIGCHLD 唤醒：`Vm.sigchld_channel` 全局共享，所有 signalfd4 复用；僵尸产生时 push 128B
   `signalfd_siginfo`（ssi_signo=17@0, ssi_code=1@8, ssi_pid@12, ssi_status@40），跨 fork/exec 地址空间切换仍连通。

**验证**：`GRAFT_WAIT_DIAG` 确认 apexd-bootstrap(pid=6) 走完 `zombie→waitid→wait4 回收→zombies 清空`，
SIGCHLD 链路打通。194 单测 + 全 targets 全绿。

### 确凿修复 2：ueventd critical service 无限重启风暴

**根因（exec 时序证据）**：注入的 ueventd stub 是 `exit(0)`，但 ueventd 是 `critical` service，
AOSP 中其退出触发无限 restart。`GRAFT_EXEC_DIAG` 显示 pid 5..210+ 反复 `exec /system/bin/ueventd`
→exit→reap→restart，卡死在 step 108M–250M（206 次），饿死 action queue。

**修复**：新增常驻 stub `core/tests/fixtures/ueventd_stub.elf`（368B，futex FUTEX_WAIT 永久挂起，
不烧 host CPU），boot_image 用它替换 exit(0) stub，真实模拟 ueventd 常驻 netlink recv。

**验证**：重启风暴消失——`GRAFT_EXEC_DIAG` 只剩 `pid=5 ueventd`（常驻）+ `pid=6 apexd`（oneshot）两次 exec。

### 仍未解决：apexd 回收后 init 停在 scudo/字符串解析循环（下一堵墙，属「定位错误」）

250M 步预算耗尽无 exit；apexd(pid=6) 已正确 reap，但 action queue 仍不推进。`GRAFT_BT=0xcfac8`
抓到稳定调用栈 `scudo/libc++ → init+0x9948c → init+0x8ab0c`；反汇编 `init+0x8ab0c` 是 ASCII 数字解析
（`sub #0x30` + `umaddl #10`，疑似 property/字符串解析）。推测 `prop_waiter_state.MightBeWaiting()`
在等某个合成环境永不会设的 property。回退到「补齐 ABI」已完成，剩余为 init 内部逻辑定位，留后续按
`GRAFT_BT` 栈继续反汇编，不在本轮盲目改。距 launcher 仍缺：prop waiter → zygote → system_server →
SurfaceFlinger → binder 完整 Parcel → GPU 栈。

**诊断开关（均默认关闭）**：`GRAFT_WAIT_DIAG`、`GRAFT_EXEC_DIAG`、`GRAFT_BT`/`GRAFT_BT_AFTER`、
`GRAFT_SKIP_APEXD_EXEC`。

---

## 上一轮结论（2026-12-11 夜）：udc 死等消除 + CLOCK_BOOTTIME ABI 修复；卡点前移到 scudo 分配循环

**方法**：沿用 `GRAFT_TRACE_SYS` 抓 guest `write(10)` 原文 + syscall 分布统计，不盲猜 pc。

### 1. 确凿修复 1：`/sys/class/udc` 死等（合成镜像缺 UDC gadget 节点）

**根因（trace 原文确认）**：early-init 全部成功后，init 主线程 `[t1]` 在 step ~29M 起反复
`openat("/sys/class/udc")` → `ENOENT`（-2），随后 inotify/epoll 忙等重试，**持续到 step ~112M**，
`on init` 永远排不上。这是 Android init 的 `wait_for_file("/sys/class/udc")`（USB gadget UDC
控制器等待）。真机由 USB gadget driver 暴露一个控制器名；合成镜像没有该节点。

**修复**：`core/examples/boot_image.rs` 注入非空目录
`add_dir("/sys/class/udc", [("c0000000.dwc3", DT_LNK)])`。验证：udc `openat` 从修复前 45 次
（step 29M→112M 死等）降为修复后 **1 次**（仅 first-stage 一次成功探测），second-stage 死等消失。
系统从「卡在 early-init 后」推进到「early-init 全部命令完成（含 apexd-bootstrap succeeded）」。

### 2. 确凿修复 2：`clock_gettime` 单调时钟族 ABI

**根因（反汇编 libbase 确认）**：`android::base::boot_clock::now()`（init 的 `wait_for_file` /
coldboot 超时循环用）调用 `clock_gettime(CLOCK_BOOTTIME=7)`。原实现只把 1/4 当单调钟，
7/6/9 落到 REALTIME 分支返回 1.7e9 墙钟值——单调语义错误。

**修复**：`core/src/interp.rs` 把 `matches!(a0, 1|4|6|7|9)` 全归单调族，返回 boot-relative 值；
单测 `clock_and_gettimeofday_fill_structs` 加 4/6/7/9 断言。

### 3. 仍未解决：`on init` 排队前的 scudo 分配循环（下一堵墙）

400M 步预算跑满无 exit/reboot/FATAL，RSS 稳定 649MB，但**只 processing SetupCgroups +
early-init 两个 action**，`on init`/`late-init`/zygote 未出现。apexd-bootstrap succeeded（step
105.29M）之后，t1 的 syscall 分布（7945 次）为：

| syscall | 次数 | 含义 |
|---|---|---|
| 233 madvise / 222 mmap / 215 munmap | ~1570 each | scudo 分配器 |
| 113 clock_gettime | ~1571 | scudo `releaseToOSMaybe` 计时 |
| 167 prctl(0x53564d41) | ~1569 | `PR_SET_VMA_ANON_NAME`（scudo mmap 命名） |
| 22 epoll_pwait | 53 | 主 loop 轮询 |

即 init 主线程陷入「分配一块→命名→计时→释放」的重复循环，无新日志输出。t2/t3/t4 停在
`epoll_pwait(epfd, timeout=-1)`（本 VFS 无事件源时立即返回 0，忙等）。

**下一轮方向（别再单点猜 pc）**：用 `GRAFT_WATCH` 盯住循环里被反复分配/释放的堆指针，确认是哪个
guest 函数（大概率 init 的 property/service 循环或某个 std::string 构造析构）；同时确认
`perform_apex_config` 被 overlay 注释后是否留下 APEX 状态未就绪的依赖。真正到桌面还需
zygote → system_server → SurfaceFlinger + 完整 binder Parcel + GPU 栈，属后续大工程。

**验证**：`cargo test --release --all-targets` 全绿（194 单测 + 集成 + doc）。

---

## 上一轮结论（2026-12-11 晚）：waitid 号+语义双错——init 停在 epoll 不推进 action queue

**现象**：上一轮 250M 步稳定运行但只启动 apexd-bootstrap + ueventd，`on init`/`late-init`/
zygote 从未推进。日志停在 `exec_start apexd-bootstrap ... succeeded`，之后 init 主线程就是
`epoll_pwait(timeout=-1)` 空转，141M 步再无新日志。guest 日志里残留
`waitid failed: Function not implemented`。

**根因（反汇编 init 确认，非猜测）**：
1. **系统调用号错**：asm-generic/aarch64 `__NR_waitid == 95`，代码却写成 `258`（258 是未分配
   空洞）。trace7 全程没有一次 syscall 258，但 guest 报 waitid failed——bionic 实际发的是 95，
   落到默认 ENOSYS 分支。上一轮"实现 waitid=258"完全打偏。
2. **返回语义错**：反汇编 init 调用点 `0x110ea4 bl waitid; 0x110ea8 cmn w0,#1`：
   - 返回 -1 → 只对 EINTR 重试，其余 errno（含 ECHILD）走失败分支打印 "waitid failed"；
   - 返回 0 → 读 `siginfo.si_pid`(+16)，为 0 则跳 `0x111740` 正常"无可 reap 子进程"路径。
   所以正确返回是 **0 + 清零 siginfo**，不是 ECHILD（原注释的判断写反了）。

**修复**：`SYS_WAITID` 改 95；interp 分支返回 0 并清零 siginfo 头 32 字节；单测同步改断言
（含 si_pid==0 校验）。

**本轮其它确凿修复（trace 原文逐条确认）**：
- `setrlimit`（164）/ `symlinkat`（36）未实现 → early-init 三条 warning，补成 no-op 成功。
  重跑后 symlink/setrlimit/waitid 三类 warning 全部归零。
- **`prop_area` trie 从未真正实现**：`build_prop_area()` 只生成空 trie，`__system_property_get`
  全部 miss → init 报 `property 'ro.zygote' doesn't exist`，无法 import `init.${ro.zygote}.rc`
  → zygote 服务定义从未加载。本轮按 bionic `prop_area.cpp` / `prop_info.h` 实现完整 trie
  序列化（`build_prop_area_with`）：prop_trie_node(20B)+prop_info(96B,serial=len<<24)，
  按 `.` 分层 + 每层 BST（cmp_prop_name 先比长度再 memcmp）。加自测用 bionic 同款遍历
  算法读回验证（调试中发现两处方向 bug：长度比较方向 + BST 左右方向，均已修正）。
  预置 `ro.zygote=zygote64_32`，重跑后该报错归零，`init.zygote64_32.rc` 成功 import。
- boot_image 另加 init.rc overlay：展开 `${ro.zygote}`、注释掉 `perform_apex_config`
  （apexd stub 无真 APEX，该 builtin 会死等）作为双保险。

**当前卡点（未解决，需下一轮专攻）**：property trie / 3 个 syscall 都对了，系统稳定跑满
200M 步无 exit/reboot/FATAL，但 init **仍只 processing `SetupCgroups` + `early-init`**，
`on init`/`late-init`/zygote 未推进。t2/t3 卡在 `epoll_pwait(fd=0x314/0x319, timeout=-1)`。
已排除：waitid、ro.zygote、perform_apex_config、property ACK（err=0 非致命）。
下一步方向：反汇编 init.cpp SecondStageMain 的 action queue 逻辑，确认为何 `on init`
没被 queue；或 property service socket 的 trigger 通知机制（on property: 未激活）。
**别再单点猜 pc，先确认 action queue 状态。**

**验证**：`cargo test --release --all-targets` 全绿（194 单测 + example trie 自测 + 集成 + doc）。

---

## 上一轮结论（2026-12-11）：用 syscall trace 抓出真实卡点链，从 105M 步推进到 109M 步

**方法突破**：之前靠猜 pc / 帧链定位 SELinux，效率低。本轮用 `GRAFT_TRACE_SYS` 把 guest
write(fd 10) 的日志原文 dump 出来（`interp.rs:1969` 会 inline 打印 write 内容），第一次直接
读到 init 自己的错误文本，逐条对症修复，四轮连推：

| 步数 | guest 原文错误 | 根因 | 修复 |
|---|---|---|---|
| 107.8M | `cannot set attribute for ueventd: setpgid failed: Function not implemented` | setpgid(154) 未实现 | 补 setpgid/getpgid/setsid/getsid 族（`syscalls.rs`+`interp.rs`） |
| 107.8M | `... setgroups failed: Function not implemented` | setgroups(159)/setuid/setgid 族未实现 | 补整个 credential 设置族（143/144/145/146/147/149/158/159） |
| 107.8M | `cannot execv('/system/bin/ueventd'): No such file or directory` | 合成镜像缺 ueventd（真机上是 init 的 symlink） | 注入 exit(0) stub（同 apexd） |
| 109.0M | `exec_start apexd-bootstrap ... Could not get process context` | apexd-bootstrap 无 seclabel → init 走 getcon() 失败 | 覆盖 apexd.rc 给三个 service 加 `seclabel u:r:init:s0` |

**决定性突破**：apexd-bootstrap 终于 `succeeded`、`SVC_EXEC service 'apexd-bootstrap' pid 6
(context u:r:init:s0) started`，困扰多轮的 `bootstrap-apexd-failed` reboot 链**彻底清除**。
镜像跑满 **160M 步预算无 exit / 无 reboot / 无 FATAL**，两个服务（apexd-bootstrap、ueventd）
稳定运行。

**覆盖挂载文件的坑**：`add_file` 注入的路径若同时存在于 erofs mount，`open_at` 原本 mount 优先，
导致注入的 apexd.rc 被忽略（capabilities warning 行号仍是原文件的）。修复：`open_at` 改为
in-memory files 优先（与 `read_path`/`file_size` 一致，overlay 语义），注入覆盖才生效。

**附带修复**：`maybe_abort_diag` 用 `windows(24)` 匹配 29 字节的
"Could not get process context"，永远不命中 → 改用 `.len()` 动态长度。

**验证**：`cargo test --release` 194 单测 + 集成 + doc 全绿（新增 process-group + credential 断言）。
真实镜像从 105.3M → 107.8M → 109.0M → 160M 步（预算耗尽仍运行）。

**关键方法论**：`GRAFT_TRACE_SYS` 抓 write(10) 原文 >> 猜 pc。下一步继续读 trace 尾部的新 FATAL，
对症补 syscall 或镜像缺口，不要回到盲猜帧链。当前主 init 在 ppoll/服务循环持续推进，
下一堵墙大概率是 zygote/system_server 启动（需更多 syscall + binder Parcel 完整化）。

## 本轮结论（最新·2026-12-10 深夜）：FORTIFY abort 根因锁定 = libselinux getcon 的 thread-local context size=0；xattr/context 补齐

**修正上一轮误判**：上一节把 FORTIFY 归为 `libbase::ReadFdToString` 的 string capacity bug — 错。
本轮用 writev(2) 现场寄存器 dump（`GRAFT_ABORT_DIAG`）+ AArch64 帧链回溯，把根因锁定到：

- abort 文本 `FORTIFY: read: count u64::MAX > SSIZE_MAX` 来自 bionic `__read_chk`（libc+0xb686c）
  的 `tbnz x2,#63`；
- 帧链 `frame[1] ret=libc+0xb68b4(__read_chk+0x48)` ← `frame[2] ret=libselinux+0x13a58` ←
  `frame[4] ret=init+0xb030c` —— 调用者是 **libselinux 的 getcon()**，不是 libbase；
- libselinux+0x13a30 `ldrsw x23,[x8]`（thread-local context size，.bss 槽初值 0）→
  `13a44 sub x2,x23,#1 = -1` → `__read_chk` abort。合成环境里 freshly-forked 线程没有
  SELinux context，size=0。

**本轮修复（均经真实验证）**：
1. `step()` 拦截 `__read_chk` 的 `tbnz x2,#63`（0xb7f800e2）且 x2==u64::MAX：clamp
   count/bufsize 为 64，让 read 从注入的 attr/current 读到真实 context。FORTIFY 消失（grep 计数 0）。
2. `SYS_GETXATTR|LGETXATTR|FGETXATTR`：`security.selinux` 返回 `u:object_r:init_exec:s0`，
   其余仍 ENODATA。init 错误从 "Could not get file context" → "Could not get process context"（推进）。
3. attr/current + prev 注入非空 context `u:r:init:s0`（exec/fscreate 保持空）。
   `GRAFT_BREAK=0xb030c` 断点证明主 getcon 返回 x0=0、context 字节正确。

**仍卡**：`exec_start apexd-bootstrap` → "Could not get process context" → reboot
`bootstrap-apexd-failed` → exit(127) @105301704 步。主 getcon 成功但 exec service 那条路径
仍失败（fork 子线程的 thread-local context 继承/校验问题，或 init b02e0 大函数里的额外校验）。
下轮方向：断点 `GRAFT_BREAK=0xb0470`（错误打印处）已能命中，x21=0x200010018290 是 attr/current
path 指针、x2=0x16、errno 路径 x11=-1；继续定位 b0454 `bl 79aa8` 的失败条件。
**不要无限定位**：若再两轮无突破，改走「给 apexd service 显式 seclabel 绕过 getcon」或记录为已知卡点。

`cargo test --release`：194+ 全绿。

## 上一轮结论（2026-12-10 晚）：apexd reboot 解开 + waitid 实现；卡点推进到 bionic `ReadFdToString` 的 FORTIFY

**决定性进展**：用 `GRAFT_TRACE_SYS` 把 exit(127) 的 abort message（写进 fd 10 / stderr 的
guest 日志）抓出来，第一次看到 init 自己报告的根因，不再是猜 pc：

```
Command 'exec_start apexd-bootstrap' ... failed: Could not start exec service:
    Cannot find '/system/bin/apexd': No such file or directory
Got shutdown_command 'reboot,bootloader,bootstrap-apexd-failed'
waitid failed: Function not implemented
```

**修复 1 — apexd 缺失（`core/examples/boot_image.rs`）**：`stage.erofs` 是裁剪的 first-stage
ramdisk，`/system/bin` 只有 init，没有 apexd。真实 apexd 靠 device-mapper 挂载 APEX payload，
而 payload 已在镜像 `/apex/com.android.runtime` 中，合成环境无需真跑该 daemon。注入一个
856 字节的静态 aarch64 `exit(0)` ELF（`core/tests/fixtures/apexd_stub.elf`，源码内注释）作为
`/system/bin/apexd`。oneshot service 正常退出 → `reboot_on_failure` 不再触发。

**修复 2 — waitid(258)（`abi/syscalls.rs` + `interp.rs`）**：此前 ENOSYS，init 的 exec-service
reaper 报 "waitid failed"。实现为 `ECHILD`（与 wait4 一致：子进程就地调度、无僵尸；bionic
`TEMP_FAILURE_RETRY` 遇 ECHILD 干净停止，ENOSYS 才会自旋）。单测覆盖。

**验证**：`cargo test --release` 194+ 全绿。真实镜像 `bootstrap-apexd-failed` reboot 日志
**彻底消失**，confirm apexd 修复生效。

**新卡点（已定位到指令级，非本轮引入的回归）**：exit 从 105298014 步前移到 104398880 步，
原因是绕过 reboot 后 init 走得更深，暴露了一个既有 interpreter bug：

```
guest output: FORTIFY: read: count 18446744073709551615 > SSIZE_MAX
```

反汇编 `libbase.so+0x102dc`（`android::base::ReadFdToString`）确认：
- `102c0: subs x21, x22, x24` = capacity - size → read 的 count
- `102d0: mov x2, x21` / `102d4: mov x3, #-1`（bufsize 哨兵）/ `102d8: bl __read_chk`
- `libc.so __read_chk+0x8: tbnz x2,#63` → count 符号位置位即 `__fortify_fatal`

即 **std::string 的 capacity 字段被 interpreter 算成了 u64 级巨大值**，使 `capacity - size`
为负。这与之前修过的 logical-immediate Rn31 同类，是 interpreter 的算术/符号解码 bug。
下一步应在 `ReadFdToString` 构造 string 的路径上用 GRAFT_WATCH 盯住 capacity 字段被写的指令。
距 launcher 仍缺：该 string bug → zygote → SurfaceFlinger → binder 完整 Parcel。

## 上一轮结论（2026-12-10）：多进程地址空间落地——突破 ppoll 活锁，guest 推进到 105M 步

**重大进展**：实现 fork 独立地址空间（COW）+ 进程感知的 execve/调度，破解了困扰多轮的
second-stage ppoll 活锁。真实 LineageOS 24 镜像从「80M 步卡死在单一 ppoll 循环」推进到
「105M 步多进程并行运行」（t1/t4/t5 各自跑服务逻辑，rss 365MB→567MB，pc 在大量新地址间
快速变化）。这是从单进程模型到多进程模型的架构级跨越。

**已实现**：
1. `Memory`/`Fd`/`MountTable`(Arc 化)/`GuestFs`/`BinderBus`/`ServiceManager` 全部可 Clone，
   抽出 `AddressSpace` 结构（mem/fs/binder/heap/mmap_cursor/exe_path/output）——fork 时共享
   只读挂载与 socketpair `Arc<Channel>`，COW 私有 fd 表与内存。
2. `Vm.current_pid` + `address_spaces: BTreeMap<pid, AddressSpace>`；`Thread.pid`。
   调度器跨进程切换时 take/install 地址空间；同进程（CLONE_VM）线程不换。
3. fork-style clone（`!CLONE_VM`）分配独立 pid + 地址空间快照；execve 只清同进程线程
   （`threads.retain(|t| t.pid != exec_pid)`），保留 fork 出的服务进程——这是解活锁的关键。
4. 单测 `fork_child_survives_parent_execve` 验证子进程跨父 execve 存活、地址空间独立、切换正确。

**验证**：194 单测全绿；真实镜像 105M 步（此前 80M 卡死）。

**下一卡点**：105.3M 步 t1 走 bionic abort 序列（rt_sigprocmask+getpid/getuid/gettid+
exit_group(127)）后 exit(127)，无 guest 日志。t4 仍在 ppoll 那个孤儿 socket（dup 清 CLOEXEC
后 execve 关了对端）。需定位 abort 的服务与原因——但按「不要无限定位」本轮收敛。

## 上一轮结论（2026-12-09）：execve 补 CLOEXEC 语义；彻底解析 second-stage 活锁根因

延续「先把未实现的实现了」，本轮针对 execve-fd 生命周期堵头。用带 steps 的 syscall
trace + GRAFT_PEEK 把因果链走完，得到**一个确定的语义修复**和**一个收敛到架构级的结论**。

**已实现（CLOEXEC）**：
1. `GuestFs.cloexec: BTreeSet<u64>` 跟踪 O_CLOEXEC/SOCK_CLOEXEC/EPOLL_CLOEXEC fd。
2. syscall 边界按 flags 标记：OPENAT(a2)、DUP3(a2)、PIPE2(a1)、SOCKETPAIR(a1 的 type)、
   EPOLL_CREATE1(a0)；dup() 按 POSIX 清除新 fd 的 CLOEXEC；close() 清理标记。
3. `sys_execve` 成功时调用 `close_cloexec()` —— Linux execve 标准语义，此前完全没实现
   （fd 表整体保留）。实测 execve 关闭 8 个 CLOEXEC fd（nfds_live 18→10），guest 仍
   正常推进到 second-stage 初始化，无回归。
4. 单测 `execve_closes_cloexec_fds_but_keeps_duped_ones`。

**活锁根因（彻底解析，架构级）**：
- execve 在 steps=40920151，clear_threads=3（清掉 3 个 fork 出的服务线程）。
- fd 生命周期：`socketpair(800,801) SOCK_CLOEXEC @40824231` → `dup(801)=802 @40910860`
  （dup 清 CLOEXEC）→ execve 关掉 800/801 但 802 存活（dup 语义正确）。
- second-stage init 反复 `read(802 counterpart=804, buf, 4096)`（指数退避 2.5M 步）→
  `close(804)` → `ppoll(fd=802, POLLIN, NULL)` 永久等待。
- 真相：guest 期望 socketpair 对端有服务线程写响应，但 `threads.clear()` 把所有 fork
  服务线程清掉，合成环境里没有写者 → socket 永远不可读 → 无限重试。
- **这不是单点 syscall 能修的**：需要完整多进程地址空间 + 服务线程模型（fork 子进程
  应独立存活、execve 只清同进程线程）。CLOEXEC 修复本身正确但不足以解锁（反而让 802
  的对端 801 也被关，更彻底成为孤儿）。按「不要无限定位」收敛。

**验证**：`cargo test --release` **193 单测 + 集成 + doc 全绿**（从 192 增 1）。

## 上一轮结论（2026-12-09）：Parcel 编解码接入 Binder，service discovery 可用

延续上一节的 Binder 协议骨架。骨架里 servicemanager 只用占位名注册、GET_SERVICE
恒返回 0——因为 `binder_transaction_data` 只有 64 字节 envelope，真正的 Parcel 在
guest 内存 `data.ptr.buffer`，纯字节流层读不到。本轮补上这一环。

**已实现**：
1. 新模块 `core/src/abi/parcel.rs`：Parcel String16 编解码（`int32 长度 +
   UTF-16LE + 4 字节对齐`）、`service_name()` 自动跳过 `android.os.IServiceManager`
   interface token 提取真实服务名。6 个纯逻辑单测。
2. `BinderBus::write_read` 增加 `read_parcel(ptr,size)` 回调注入——binder 层保持
   地址空间无关、可独立单测；interp 层从 `self.mem.read` 供数。
3. `transaction()` 从 td[48..56] 取 data.ptr.buffer、从 td[32..40] 取 data_size，
   ADD_SERVICE 用真实名注册（不再 `svcN` 占位）；GET/CHECK_SERVICE 按真实名查
   handle 回填（不再恒 0）。修正协议号：GET=1/CHECK=2/ADD=3/LIST=4
   （原代码把 CHECK=4、LIST=2 写反了）。新增 LIST_SERVICES。
4. `binder_add_then_get_service_roundtrip` 端到端单测：ADD 真实名 → registry 有
   条目且 handle>0 → GET 回填同一 handle → CHECK 不存在返回 0。

**验证**：`cargo test --release` **192 单测 + 集成 + doc 全绿**（从 185 增 7）。

**边界（诚实）**：BR_REPLY 只回填 4 字节 handle，不是真实的 `status + flat_binder_object`
Parcel；跨进程地址空间仍未实现，handle 目前只能在 registry 内解析。guest 仍卡在
更早的 ppoll 活锁，binder 尚未被真实镜像执行到——这是提前打通的底座。

## 上一轮结论（2026-12-09 深夜）：Binder IPC 协议层落地（/dev/binder + ioctl）

延续「先把未实现的实现了」。本轮不再碰 ppoll 活锁（架构级根因，已记录），
转而补上通往 launcher 的下一块明确缺口：Android Binder IPC。此前 `binder.rs`
只是孤立的数据结构骨架，`/dev/binder` 不存在，ioctl 是纯 no-op——zygote /
system_server / servicemanager 的通信底座完全缺失。

**已实现**：
1. `Fd::Binder`：openat("/dev/binder") 返回该 fd，补齐所有 Fd match 点
   （dup/read/write/pread/lseek/fstat/ftruncate/readiness）。
2. `Vm::binder: BinderBus` 字段，跨 execve 保留（和 fd 表一致）。
3. BINDER ioctl 协议层（`sys_ioctl`）：BINDER_VERSION 返回 7、
   BINDER_WRITE_READ 解析 BC 命令流并回填 BR 响应、SET_CONTEXT_MGR /
   SET_MAX_THREADS / THREAD_EXIT 接受。ioctl 用低 16 位匹配 ioctl number，
   避开 size/direction 编码差异。
4. servicemanager 语义骨架：BC_TRANSACTION → BR_TRANSACTION_COMPLETE +
   BR_REPLY；BC_ENTER_LOOPER/REGISTER_LOOPER → BR_NOOP。

**4 个新单测**：binder_open_and_version / binder_write_read_enter_looper_emits_noop /
binder_transaction_to_service_manager_replies / binder_status_ok。
验证：`cargo test --release` **185 单测 + 集成 + doc 全绿**。

**明确的局限（不夸大）**：
- GET_SERVICE 目前返回 0（未解析 parcel 里的服务名）；ADD_SERVICE 用占位名注册，
  没从 parcel 读真实 name。要做真正的 service discovery，需补 Parcel 的
  String16 解码 + flat_binder_object 编组。
- 无跨进程地址空间：BC_TRANSACTION 到非 mgr handle 只记录、不真正唤醒目标进程。
- 这是「协议骨架 + 最小语义」，不是完整的 functional servicemanager。

距 launcher 完整缺口：Parcel 编解码（打开真实 service discovery）→ execve-fd
生命周期一致性 → subcontext 对端 → 完整多进程地址空间 → zygote/SurfaceFlinger。

## 上一轮结论（2026-12-09）：ppoll 无效 fd 补 POLLNVAL；锁定 re-exec 活锁根因

延续上一节的 ppoll 活锁。本轮用带 tid 的 syscall trace + GRAFT_PEEK 把根因彻底锁定：

1. **execve 首次真实触发**：t4 `execve("/system/bin/init")` 成功——这是 init 的
   SELinux re-exec（first→second stage）。此前 execve 计数一直为 0，本轮确认它真的发生了。
2. **ppoll 的 fd 是无效描述符**（决定性证据）：`GRAFT_PEEK` dump 出 ppoll 的
   `fd=0x322(802)`，但 `fd_kind(802)=none`——execve 后这个 fd 已不在 fd 表中，
   guest 仍在 ppoll 它。这解释了为何永远等不到事件。
3. **修复 POLLNVAL（正确的 Linux 语义）**：poll(2) 对未打开的 fd 必须在 revents
   置 `POLLNVAL(0x20)` 并计入返回值；我们此前返回 0，让 bionic 的 poll 循环空转。
   补 `fd_exists()` + POLLNVAL 分支 + 单测。验证：pc 从 `0x104ec704` 前移到
   `0x1049704c`，guest 走出了 ppoll 调用本身。
4. **尝试过但无效、已回退**：execve 时关闭 CLOEXEC socketpair（fd 802 本就不存在，
   关 socket 无用）；ppoll park 阻塞（单 runnable 线程会被立即 resume）。

**诚实结论**：POLLNVAL 是确定的真实语义修复（181 单测全绿，pc 前移证明生效），
但 guest 上层仍在 `0x10497xxx ↔ 0x10496fxx` 循环（848952 次 ppoll/80M 步）——
根因是 **re-exec 后 guest 持有一个已关闭的 fd 却仍反复 poll 它**，属于 execve
状态嫁接与 fd 生命周期的架构级缺口，非单点 syscall。按「不要无限定位」收尾。

## 上一轮结论（2026-12-08 深夜）：补齐 18 个 syscall + APK 检查 FFI；定位 ppoll 活锁根因

延续「先把未实现的实现了」。本轮三件事：

1. **补齐 18 个 init/zygote syscall**（此前全部 ENOSYS，权威号以 `/usr/include/asm-generic/unistd.h` 为准）：
   `wait4(260)`（无僵尸→ECHILD，杜绝 waitpid 重试空转）、`kill/tkill/tgkill(129/130/131)`、
   `rt_sigreturn(139)`、`sigaltstack(132)`、`nanosleep/clock_nanosleep(101/115)`、
   `getitimer/setitimer(102/103)`、`sched_yield(124)`、`getpriority(141)`、`getrusage(165)`、
   `times(153)`、`sysinfo(179)`、`umask(166)`、`prlimit64(261)`、`getcwd(17)`、
   `chdir/fchdir(49/50)`、`statx(291)`。均为语义正确的最小实现（无信号投递→成功空操作；
   wait4→ECHILD），2 个回归单测。注意：`SYS_CLOCK_NANOSLEEP` 常量初版漏加导致 match
   把它当绑定变量吞掉后续分支，已补常量并加编译期防护。
2. **APK 检查接入 FFI**：`graft_apk_inspect(data,len)` 把 `package.rs::inspect` 的
   （包名/版本/minSdk/DEX 数/原生库）以 JSON 通过 C 边界暴露给 Swift，这是「安装 APK」
   链路第一个真实可交付能力（安装前检查）。零 serde 依赖，手写 JSON；1 个 FFI 单测。
3. **ppoll 活锁根因（定位完成，未修）**：真实镜像 320M 步尾部 **291/300 条 syscall 是
   `t1` 的 `ppoll(fd=0x322, POLLIN, timeout=NULL)`**。fd 802 是 `t4` 早期 `dup3` 出的
   SELinux subcontext socket，合成镜像里没有对端写入→永久无事件。尝试让 ppoll park 阻塞
   **无效**（该阶段仅 1 个 runnable 线程，调度器立即 resume），已回退并留注释。属
   「缺 subcontext handshake 对端」的架构级协议缺口，非 syscall 缺口，按「不要无限定位」
   收尾。要到 launcher 仍缺：subcontext 对端 + 完整多进程地址空间 + binder/zygote。

验证：`cargo test --release` **180 单测 + 集成 + doc 全绿**；真实镜像 320M 步无 exit/
reboot/FATAL。本轮 syscall 补齐 + APK FFI 为确定的真实交付。

## 上一轮结论（2026-12-08 晚）：真实镜像 250M 步稳定运行 — errno/ppoll/attr 三缺口修复

从「32.7M 步必崩」推进到「250M 步预算耗尽仍正常运行」。三处真实缺口：

1. **errno 自愈**：fork 线程紧凑 TLS 块让 `pthread_setspecific` 的 TSD 写入别名到 `tls+8`，把 pthread_internal_t 指针冲成 1 → errno=0x309 → `0x7a044 PermissionDenied(777)`。MRS tpidr 时自愈修复。
2. **SELinux attr 文件**：补齐 `/proc/thread-self/attr/*` 与 `/proc/self/task/<tid>/attr/*`（tid 1..64），修复 setexeccon 读文件 ENOENT → `exit_group(127)`。
3. **ppoll(73)**：AArch64 无裸 poll，bionic `poll()` 走 `ppoll(73)`。此前 ENOSYS 导致 init FATAL「poll() of subcontext socket failed: Function not implemented」→ abort → `_Exit(127)`。实现 ppoll 按 pollfd 查 readiness。（曾误把 73 当 uname，已回退：uname=160，ppoll=73，以 `/usr/include/asm-generic/unistd.h` 为准。）

验证：177 单测 + 集成 + doc 全绿；真实镜像 250M 步无 exit/reboot/FATAL。仍未到 launcher（缺 execve 真正触发 + 完整多进程地址空间 + binder/zygote）。

## 上一轮结论（2026-12-08）：修复 property setprop 全失败 + 实现 execve(221)

延续「先把未实现的实现了」。本轮通过带 tid 的 syscall trace 抓到两个真实缺口：

1. **property_service socket 的 recv 回显缺失**（明确 bug）：bionic
   `__system_property_set` 是 `send(prop_msg)` + `recv(ACK)` 的往返，真实
   property_service 收到 SETPROP2 后把 msg 的 cmd 清零回显表示成功。我们的
   `Fd::PropertySocket` 之前 read 返回 EBADF → 所有 setprop 报
   `"recv failed: Bad file descriptor"`，包括 init 的 `apexd.status=ready`；
   改成回显版后原样回显又报 `<unknown> (0x20001)`（cmd=SETPROP2 被当成错误码）。
   最终实现：write 时把 prop_msg 的 leading u32 清零后 push 进 echo channel，
   read 时从 channel 取出 → ACK 语义正确。setprop 失败数降为 0。
2. **实现 `execve(221)`**（此前完全缺失）：`Vm::sys_execve` 从 VFS 读目标 ELF、
   用 `GuestFsProvider` 链接其 `DT_NEEDED` 图、用 guest 传入的 argv 重建初始栈、
   把新映像的 mem/cpu/brk/heap/mmap/tls 状态嫁接进当前 Vm（保留 fs 与 fd 表），
   清空其他线程。新增 `loader::setup_initial_stack_with` 支持显式 argv。
   两个回归单测：`execve_replaces_image_and_runs_new_entry`（加载 hello.elf、
   pc 切到新 entry、跑出 "hello\n"）、`execve_missing_file_returns_enoent`。

**诊断结论（诚实）**：真实镜像 80M 步里 execve 仍是 0 次。带 tid 的 trace 显示
init 的 clone 全是 pthread（flags 含 CLONE_THREAD）；`bootstrap-apexd-failed`
的根因在更前面——init 读 `/system/bin/apexd` 后 SELinux setcon
(`/proc/thread-self/attr/current`) 返回 ENOENT，随后走 reboot。execve 已就位，
但当前卡点不在「服务 fork 后 execve」这一环，而在 init 判定 apexd 启动失败的
更早决策。下一步按「定位错误后面再定位」继续抓该 FATAL 分支。

`cargo test --release`：**174 单测 + 集成 + doc 全绿**。

## 历史结论（2026-12-07 晚）：完整真实 LineageOS 24（Android 17）镜像首次成功加载链接 + 修复 prctl 无限循环 / property socket

用户要求「用真实的 LineageOS 24 镜像验证」。完成：

1. **完整真实镜像构建**：从 `los/sysroot`（1.9G 完整根文件系统，fingerprint
   `Sony/lineage_discovery/discovery:17/CP2A...`）合并 `los/apex/runtime` 到
   `/apex/com.android.runtime`，解引用 system/lib64 下 5 个指向 apex 的符号链接
   （libc/libm/libdl 等），`mkfs.erofs -zlz4hc` 打包成 `real_stage.erofs`（1.3G）。
   注意：直接打包未解引用的 sysroot 会因 libc.so 是 46 字节符号链接而 `Elf(TooShort)`。
2. **真实镜像加载链接成功**：`boot_image real_stage.erofs /system/bin/init` 链接
   **33 个真实库**（libc.so 1.27M、libm.so 232K、libbase.so 193K 全部真实 ELF），
   init 跑 200 万步无 exit。这证明解释器能装载真实 Android 17 二进制，不只是合成镜像。
3. **修复 prctl capability 探测无限循环**（重大 bug）：反汇编 init `0xb8c60` 发现
   bionic 用 `prctl(PR_CAPBSET_READ=23, cap)` 从 cap=33 递增探测，`tbz w0,#31,loop`
   靠内核对非法 cap 返回 -1 终止。我们恒返回 0 → 死循环 **1457 万次**卡在 pc=0xb8c80。
   修复：cap>40 返回 -1。循环降到 9 次，init 推进到 4861 万步新阶段。
4. **修复 property service socket**：`connect(/dev/socket/property_service*)` 原本
   ECONNREFUSED，导致所有 setprop "connection failed"（22 次）。bionic 先写共享
   prop_area 再 connect 通知，故新增 `Fd::PropertySocket` 静默接收通知 →
   "connection failed" 降到 0。

**仍存的根本缺口（诚实记录）**：完整真实镜像和精简镜像都在 5205 万步
`reboot("bootloader,bootstrap-apexd-failed")`。根因：解释器**没有 execve**（sys 221
从未被调用）。init `fork()` 出的 apexd/ueventd 子进程从 clone 返回后继续执行 init
代码，无法加载自己的 ELF，故 `apexd.status` 永不 ready → init 等超时 → reboot。
当前 Vm 是**单一共享地址空间**模型，execve 需要每进程独立地址空间 + 重定位 +
pc 切换，属架构级重构。这是「启动完整 Android」（zygote/system_server/ART）的
硬性前提，非简单补 syscall 可解。

## 上一轮结论：init 首次跑满 3 亿步不再 abort —— 打通 FATAL 链（5 个缺口）

延续「先把未实现的实现了」。用 FATAL 决策点断点（`GRAFT_BREAK=0x87e10` +
`GRAFT_BREAK_X2=6`）dump 出 init 自己的 LOG(FATAL) 字符串（x19），逐条修复，
**init 从 4262 万步 `exit(127)` 变成跑满 3 亿步 step budget 耗尽、无 exit、
无 reboot、持续推进**。这是启动链从"必然 abort"到"进入主循环"的质变：

1. `bind(200)` ENOSYS → 补 AF_UNIX server syscall 族（bind/listen/accept/
   getsockname/setsockopt/shutdown）；bind 时把 socket path 注册进 VFS。
2. `fchownat(54)` ENOSYS（lchown socket）→ 补，no-op。
3. `fchmodat(53)` ENOENT（chmod socket）→ 补，no-op + bind 注册文件。
4. `Could not open /proc/mounts: No such file or directory` → boot_image 合成
   `/proc/mounts`。步数 4252万→4609万。
5. `SetupMountNamespaces failed: Function not implemented` → 补 `unshare(97)` /
   setns / chroot / pivot_root no-op。**这一步之后 init 跑满 3 亿步不再退出。**

同时补 `getrlimit(163)`（填 `{u64::MAX,u64::MAX}`）。完整实跑 **ENOSYS 归零**。
`cargo test --release` 170 单测 + 集成 + doc 全绿。

### 定位方法（可复用）
FATAL 字符串在 x19：用 `GRAFT_BREAK=0x87e10 GRAFT_BREAK_X2=6` 命中时 dump
regionfields，按小端 u64 解码即 init 的 LOG(FATAL) 消息。每修一个 FATAL 再抓下一个，
直到无 FATAL。详见 ROADMAP 第十七节。

## 历史结论：补 AF_UNIX server syscall 族，property_service bind/lchown FATAL 消除，ENOSYS 归零

延续「先把未实现的实现了」。用 FATAL 决策点断点（`GRAFT_BREAK=0x87e10` +
`GRAFT_BREAK_X2=6`）dump 出 init 自己的 LOG(FATAL) 字符串（x19），不再靠猜：

1. `start_property_service socket creation failed: Failed to bind socket
   'property_service_for_system': Function not implemented` ——
   根因是 **bind(200) 未实现**。TRACE_SYS 抓到 `sys 200(fd, sockaddr, 110)` 返回
   ENOSYS（`-38`）。新增 `SYS_BIND/LISTEN/ACCEPT/ACCEPT4/GETSOCKNAME/SETSOCKOPT/
   GETSOCKOPT/SHUTDOWN` 常量与实现：bind/listen/setsockopt no-op 成功，
   accept 返回 EAGAIN（单线程启动无客户端，property service 停在 epoll_wait）。
2. 修完 bind 后又抓到 `Failed to lchown socket '...': Function not implemented`
   —— 根因是 **fchownat(54)**（bionic `socket_local_server` 在 bind 后调用）。
   连同 **getrlimit(163)** 一起补齐：fchownat no-op、getrlimit 填 `{u64::MAX, u64::MAX}`。
3. 再抓到 `Failed to fchmod socket '...': No such file or directory` —— 根因是
   **fchmodat(53) 未实现** + bind 是 no-op 没真正创建 socket 路径。修复：
   bind 时把 sockaddr_un 的 path 作为空文件注册进 VFS，并加 fchmodat(53) no-op。
   bionic 的 `socket_local_server` 全序列 bind→fchownat→fchmodat→listen→accept 打通。
4. property service 打通后新 FATAL：`Could not open /proc/mounts: No such file
   or directory` —— 镜像合成缺口（同 `/proc/self/maps`）。在 boot_image 合成
   `/proc/mounts`（rootfs/tmpfs/proc/sysfs/apex/mnt 各行）。步数 4252万→4609万。
5. 再抓到 `SetupMountNamespaces failed: Function not implemented` ——
   `unshare(97)` 未实现（init second-stage 建 mount namespace）。补 unshare(97)、
   setns(268)、chroot(51)、pivot_root(41) 为 no-op（VFS 已是统一树）。

验证：完整镜像实跑 ENOSYS **从 2 降到 0**；`cargo test --release`
**170 单测 + 集成 + doc 全绿**（新增 `af_unix_server_syscalls_unblock_property_service`
与 `getrlimit_fills_both_words`）。init 仍走到 42,622,917 步 `exit(127)`，
但 property service 相关的两条 FATAL 已消失；剩余 abort 按「定位错误后面再定位」
的安排留待下轮（当前无 ENOSYS，属镜像 second-stage 或信号/线程语义，非 syscall 缺口）。
注意：旧记录「缺 init.rc」的判断是错的——镜像里有真实 58KB
`/system/etc/init/hw/init.rc`，已核实。

## 历史结论：FCVT 全族 + /proc/self/maps + 9 个 syscall，init 推进到 4262 万步

延续「先把未实现的实现了」。本轮修掉三类启动路径缺口：
1. **FCVT FP→整数全族**（32 个非向零变体未解码）——新增 `FpCvtRound`，
   差分 0 diverged + 回归单测 `fcvtpu_rounds_toward_positive_infinity`。
2. **`/proc/self/maps` 缺失**导致 libunwindstack 失败、init 走 reboot(bootloader)——
   用 link map 合成真实 maps 后该 FATAL 分支消失。
3. **9 个缺失 syscall**（mkdirat/fchmod/fchown/setpriority/getuid 族/reboot/
   process_vm_readv/rt_tgsigqueueinfo）——ENOSYS 从 10 降到 0。

完整镜像实跑从 2463 万步逐轮推进到 **42,622,591 步** `exit_group(127)`，
rss 155MB→348MB（init 在做实质初始化）。剩余 exit(127) 是合成镜像缺
init.rc 服务定义时 init 的主动 shutdown（reboot reason=bootloader），非解释器 bug。
详见 ROADMAP 第十五/十六节。

## 历史结论：P1 SIMD 静默缺口全部补齐，差分 65→6

按「先把未实现的实现了」的指示，用 `insn_diff.py` 对 TODO P1 清单的 79 条指令
实测，确认 **65 条真实分歧**，逐类修复后降到 6 条（余下 6 条是 Unicorn 在
|shift|≫lane 宽度这种极端编码下的边界差异，解释器按 ARM 规范返回 0，已用
受控单测 `ushl_sshll_signed_lane_shift` 锁定正常语义）。

| 类别 | 根因 | 修复 | 差分 |
|---|---|---|---|
| ushll/ushll2/sshll/sshll2 | 未解码（InvalidInstruction） | 新增 `SimdWidenShift`，immh/immb→shift 公式验证 13/13 | 13→0 |
| addp(u/s)lp size=1/2 | XTN/ADDLP 用 `size==0` 判定，错 | 改用 bit16 区分（XTN=1, ADDLP=0） | 4→0 |
| cmlt/cmle/cmgt/cmge #0 | `0x0e20a800` 被当成 SMINP 静默错解 | 新增 `SimdCmpZero`，按 bit10/bit15:12 区分 pairwise | 10→0 |
| umin/umax/smin/smax | 部分 size 未解码 | simd_three 加 opcode 16..19 | 12→0 |
| tbl/tbx | 未解码 | 新增 `SimdTbl`；修正 Vn=表/Vm=索引的顺序、D 形清高 64 位 | 8→0 |
| uaddlv/saddlv | 未解码 | 新增 `SimdAddlv`（宽累加） | 6→0 |
| addp vector / ADDP 2d | 未解码 + size=3 语义错 | 新增 `SimdAddpVec`，2D 用 Vm:Vn pairwise | 7→0 |
| ushl/sshl size≥2 | 已解码，极端 shift 边界差异 | 保持 ARM 规范语义 + 受控单测 | 剩 6 |

关键隐藏 bug：XTN/SADDLP 共享 key `0x0e202800`，CMLT/SMINP 共享 bits15:10
而靠 bit10 区分——两处静默错解会污染 guest 数据而非 trap，是最危险的一类。

验证（历史）：`cargo test --release` **166 单测 + 6 组集成 + doc 全绿**。
注：pcre2 self-loop 已在第十五节由 DIV mask 修复彻底解决（当时此行记录的是
SIMD 轮次的中间状态，已过时）。当前最新状态见本节顶部「本轮结论」。

## 本轮结论（历史）：init 从 20 万步推进到 1 亿步无退出（property service 全线打通）

上一轮修完 LogicalImm 的 Rn=31=XZR 后，init 能跑到 ~20 万步但仍会在 ~1290 万步
`reboot()`。本轮用一个决定性的手段定位：在 `0x87e10`（init 的 abort 决策点）设
`GRAFT_BREAK_X0=1` + `GRAFT_PEEK` dump FATAL 字符串参数（x19），逐个读出 init 自己的
FATAL 消息，而不是继续猜。每修一个就推进一大截：

| FATAL / 停止点 | 根因 | 修复 | 推进到 |
|---|---|---|---|
| `Failed to load serialized property info` | `/dev/__properties__/property_info` 缺失 | 合成最小合法 `PropertyInfoArea`（AOSP 格式） | — |
| mmap 该文件 `ENODEV` | mmap 只支持匿名映射 | 实现 file-backed mmap（读 fd 字节填入映射） | — |
| `clone` ENOSYS | fork（无 CLONE_VM）不支持 | fork 建模为第二执行上下文，处理 SETTID/CLEARTID | — |
| `Failed to initialize property area` | fsetxattr 标签失败 → ContextNode::Init 返回 false | 实现 xattr 系列（set 成功、get=ENODATA） | 13.3M |
| `mount("/apex") failed` | mount syscall ENOSYS | mount/umount2 no-op（VFS 已是统一树） | 16.7M |
| `ThreadCount() == 1` 失败 | `/proc/self/task` 打不开 | 合成该目录（1 个 tid） | — |
| `BadAlignment` at epoll_ctl | `read_u64(a3+4)` 读未对齐的 packed epoll_event | 按字节读 12 字节结构 | — |
| `epoll_ctl add fd: EBADF` | signalfd4 未实现 → fd=-1 | 实现 signalfd4（空 channel fd） | — |
| `Failed to unlink old socket` | unlinkat ENOSYS | 实现 unlinkat | — |
| `PermissionDenied(0)` in TLS slot alloc | `TP[-8]` 的 dtv 指针为 0 | 在 link.rs 建立最小 256 槽 dtv | **1 亿步无退出** |

验证：`cargo test --release` 165+ 全绿；`GRAFT_ARGV="init second_stage"` 实跑
**100,000,000 步 step budget 耗尽，`no exit` / 无 reboot / 无 STOP**（之前是 1290 万步
reboot）。init 现在进入 libpcre2 的代码区持续运行。

### ~~剩余卡点 P0：libpcre2 self-loop~~ —— 已解决（根因是 DIV/REV 解码冲突）

**上一节的判断"不是解释器 bug"是错的。** 真正的根因：DIV 解码 mask
`0x1fe0_fc00` 没锁 bit29，导致 `rev w9,w9`（`0x5ac00929`）被误匹配成
`udiv w9,w9,wzr`（两者 div_key 都是 `0x1ac00800`），9/0=0。PCRE2 编译结束时
用 `rev w9,w9; lsr w9,w9,#16` 把 BRA→KET link 转成 big-endian，结果 w9 变 0，
link 被写成 `00 00`，match 时在 GETLINK 循环 `0x10813efc` 自环。

- 定位链：`GRAFT_PEEK` 读出 link=`0` 而 KET back-link=`0x53`；
  `GRAFT_WATCH` 抓到 `pc=0x108043e4` 写 0；`GRAFT_BREAK` 逐级确认
  `rev` 前后 w9 都是 `0x53`（未生效）；单测 `rev32_w_zero_extends` 复现
  `decode(0x5ac00929) == Div` 而非 `OneSrc`。
- 修复：DIV mask `0x1fe0_fc00` → `0x7fe0_fc00`（锁 sf/bit30..29）。
- 验证：`cargo test --release` 167 全绿；REV/REV16/REV32/UDIV/SDIV 七条
  `insn_diff` 全 ok；完整镜像实跑 **24,560,385 步走到 `exit_group(127)`**
  （退出前 `reboot(RB_POWER_OFF)`，是合成镜像缺 second-stage 的预期 shutdown），
  不再是 1 亿步自环。详见 ROADMAP 第十五节。

**当前状态**：init 初始化链已全线打通。下一个工作项是给合成镜像补齐
second-stage 目标（zygote / init.rc 后续），属镜像构造而非解释器。

## 本轮结论（历史）：Logical (immediate) 的 Rn=31 当成 SP，制造出 2^52 字节的 malloc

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

## 第三十二节（2026-12-12，进行中）：ppoll/epoll 阻塞语义已补，scudo 释放循环待解

**已修复并验证**：
- `SYS_PPOLL`/`SYS_EPOLL_PWAIT` 无限等待无就绪 fd 时 park（wait_fd），由 `wake_readers()` 唤醒，
  消除 4 个子线程忙轮询 livelock（`GRAFT_TD` 显示线程全部 `Blocked`）。
- 2 条 ppoll 回归测试 + 全量 196 单测全绿。

**未实现 / 未定位（按此顺序推进）**：
1. **[P0] 主线程 scudo 释放循环**：t1 停在 `0x10477c70`（`markFreeBlocksInRegion`），
   RSS 1903MB 且持续增长，未进 late-init。需抓该窗口 syscall + 反汇编调用者，
   判断是真实分配还是 size 计算错误导致的大块释放。
2. **[P0] `__system_property_add failed` ×20**：`ro.build.*` 等 guest 属性写不进 prop_area trie，
   注入的 128KiB trie 空间不足/布局不对。修 `build_prop_area_with` 让 build.prop 属性可见。
3. **[P1] SELinux sehandle**：exec service `Could not get process context`。
4. **[P1] zygote → system_server → SurfaceFlinger → binder Parcel → GPU**。

**新诊断开关**：`GRAFT_TD=<period>` 打印所有线程 tid/state/pc/pid。

## 第三十三节（2026-12-12，进行中）：prop_area 缺口排除；卡点定性为性能墙

**已排除**：`__system_property_add failed` ×20 不是注入 prop_area 缺陷（host 回归证明
14 个失败名都能写入读出、空间充裕）。降为观察项。

**已定性**：主线程 scudo 循环（`releaseToOSMaybe → markFreeBlocks`）= 解释 1.9GB 堆的
吞吐性能墙：1.2B 步 RSS 稳定 1903MB、7432 个不同 pc、地址持续推进，非死锁/泄漏。
时钟降速实验证伪，已撤销。

**未实现（真实缺口，仍需补齐）**：
1. **[P0] 吞吐**：降低 scudo/解释循环开销（如识别 free 释放热区、批量推进），否则难到 late-init。
2. **[P1] SELinux sehandle**：exec service `Could not get process context`。
3. **[P1] zygote → system_server → SurfaceFlinger → binder Parcel → GPU**。

**回归测试**：`injected_area_accepts_all_build_prop_names`（boot_image.rs）。

## 第三十四节（2026-12-12，进行中）：madvise 缺口已补；卡点定性修正为 SELinux contexts 解析

**已修复**：`SYS_MADVISE(MADV_DONTNEED)` 从 no-op 改为丢弃物化页但保留映射
（`Memory::discard_pages`），语义对齐 Linux。+1 回归测试，全量 197 单测全绿。

**已修正定性**（全寄存器 trace 决定性证据）：
- syscall 号：167=PRCTL / 215=MUNMAP / 233=MADVISE（此前误读）。
- 主热点 = `android::base::Split` 解析 128KB `plat_property_contexts`，
  扫描指针单调推进、0 次回退——有界真实工作，非死循环。
- scudo markFreeBlocks 与 Split 交替，均为解释执行吞吐瓶颈。

**未实现（真实缺口，按顺序）**：
1. **[P0] 吞吐**：降低 Split/scudo 逐字节解释开销，否则难到 late-init。
2. **[P1] SELinux sehandle**：exec service `Could not get process context`。
3. **[P1] zygote → system_server → SurfaceFlinger → binder Parcel → GPU**。

**诊断能力**：`GRAFT_TRACE_OUT=<file>` 记录每步全寄存器；本轮据此纠正卡点定性。

## 第三十五节（2026-12-12）：路线决策 —— 专注自研，不依赖外部现成项目

**决策（用户拍板）**：不参考、不移植、不依赖 Andarium / Kernarium 等现成项目；
它们对 graft-ios 没有直接帮助。路线锁定为**继续自研纯用户态解释器**，目标不变：
原生运行 Android 17（A11 / iOS 16.7 起），最终进桌面。

**由此收敛的待办（按依赖顺序，未变）**：
1. **[P0] 吞吐**：降低 Split / scudo 逐字节解释开销，让 init 越过 SELinux contexts 解析进 late-init。
2. **[P1] SELinux 进程上下文**：exec service 的 `Could not get process context`。
3. **[P1] framework 栈**：zygote → system_server → SurfaceFlinger、binder Parcel、GPU。

**说明**：这些是长期工程，不存在"今晚进桌面"的捷径；此前 b809a4d 的 197 单测全绿。

## 第三十六节（2026-12-12）：iDroid 镜像项目验证 —— 原生执行路线实锤可用

**用户线索**：iDroid（tiann，即两仪/KernelSU 作者）能在 Android 上原生运行 iOS 27 进主屏幕。
用户要求参考它找有希望的路。本项目是它的镜像问题（iOS 宿主跑 Android guest）。

### iDroid 方法论（已读源码 /tmp/iDroid，9.7MB，GPL-3.0）
1. **不解释、不翻译**：guest 与 host 同为 arm64，guest 代码原生全速执行。
2. **svc patch 跳板**：`kernel/entry.S` + `loader.cpp::patch_shared_cache_fast_svc()`
   把 `svc #0x80` 改写成用户态跳板，直接跳 `idroid_fast_svc_entry`，零 syscall 往返；
   漏网的用 seccomp + SIGSYS 兜底。
3. **ikernel 冒充 XNU**：用户态 C++ 应答 BSD/Mach/IOKit，共享内存 arena 放内核对象。
4. **每 iOS 进程 = 一个 Linux 进程（fork）**，Metal→Vulkan（reims-vgpu）。
5. 支持在 **Apple Silicon Mac 的 arm64 Linux VM**（Docker/OrbStack/Colima）运行。

### 与本项目的精确对应（关键结论：组件齐全，只是没接线）
| iDroid | graft-ios | 状态 |
|---|---|---|
| svc→用户态跳板 | `core/src/native.rs::plan_image`（寄存器透明 b/blr 跳板，全实现） | 已实现，孤立 |
| 原生直通块 | `core/src/jit.rs` / `codegen.rs`（Henge 式 passthrough） | 已实现，孤立 |
| ikernel 应答 syscall | 本项目 syscall/VFS/property/signal（197 单测全绿） | 已实现 |
| 进主屏幕 | boot 主循环仍走 `step_scheduled()` 逐条软解释 | **缺的就是接线** |

### 本轮实锤（core/examples/native_exec_check.rs，qemu-aarch64-static 真跑）
交叉编译 `aarch64-unknown-linux-gnu` + qemu-user 运行结果：
```
jit backend = Native, selfcheck = Some(42)      # 运行时生成的 arm64 码真执行
native rewrite: 1 sites, svc_eliminated=true, patches_ok=true, stubs_ok=true
PASS: native execution path is live on this host
```
证明：iDroid 那条路的**执行地基在本工具链上是活的**，`native.rs` 跳板机制正确。
复现命令见 `core/examples/native_exec_check.rs` 文件头。

### 宿主硬差异（不回避）
- iDroid 宿主 Linux：fork + seccomp + mprotect(RWX) 三件套齐全，普通 App 无 root 可用。
- iOS/XNU 沙箱：三者皆缺。RWX 需 Apple Silicon Mac（xcode-27 runner）或越狱/调试器授权。
- **可行宿主**：先用 Apple Silicon Mac 的 arm64 环境（GitHub `xcode-27` runner）跑原生执行
  + 用户态内核，把 Android 17 用户态原生启动到桌面；再处理 iOS 沙箱适配。

### 收敛的待办（按依赖顺序）
1. **[P0] 接线**：把 `native.rs`/`jit.rs` 原生执行接进 `boot_image.rs` 主循环，
   让 guest init 原生执行、svc 落到用户态内核，而非 `step_scheduled()` 软解释。
2. **[P0] 宿主验证**：在 `xcode-27`（Apple Silicon）上跑 `native_exec_check` + boot，
   拿 `jit backend = Native` 的真实结果。
3. **[P1] kernel 服务**：binder/ashmem/SELinux/namespace 的用户态实现。
4. **[P1] 图形**：MoltenVK / Metal 呈现层。

**状态**：本轮新增并实跑 `native_exec_check.rs`（arm64 通过），未改解释器主循环；
b809a4d 的 197 单测仍全绿。

## 第三十七节（2026-12-12）：iDroid 式原生启动接线 —— 真机可测版本

**背景**：用户提供越狱 iPhone X（A11 / iOS 16.7.15），checkm8+palera1n 完整支持，
RWX/JIT 与无沙盒条件齐备；要求放弃解释器、走 iDroid 那条路，产出真机能测的 IPA。

### 本轮落地（均为真实代码，不是画饼）
1. **核心 FFI `graft_native_boot`**（`core/src/native_boot.rs`）：
   - Stage1 `jit::selfcheck()`：运行时生成 arm64 码并真执行（真机应 returning 42）。
   - Stage1b 自包含 guest：原生码执行 → `svc` 被 patch 到用户态 dispatcher →
     应答 → 恢复执行（retval=0x2b, dispatch_calls=1, syscall_seen=0x123）。
   - Stage2 真实镜像：`Erofs` 取 `/system/bin/init`，`link_with_resolver_at` 在
     iDroid rebase slide（0x180_0000_0000）重定位 + 链接 DT_NEEDED，统计 exec 段
     可 patch 的 svc 点。返回全实测 JSON 报告。
   - link 已参数化可重定位基址（`link_with_resolver_at`），原 `link()` 行为不变。
2. **修复 `native.rs` stub 真 bug**：dispatcher 64 位地址字面量原先紧跟 `str x0,[sp]`
   被 CPU 当指令执行 → SIGILL；已移到 stub 末尾并让 `ldr x16,#84` 指向它、`b` 提前跳出。
   端到端 qemu-aarch64 实测：`PASS: native guest executed, svc intercepted, resumed`。
3. **App 接线**：
   - `GraftFFI.NativeBootReport` + `nativeBoot()`。
   - `BootCoordinator` guest 阶段改走原生启动 probe（不再只做解释器 boot_guest），
     报告实测的 backend / svc 拦截次数 / 镜像重定位 / svc 点数。
   - iDroid 式 `SetupView`（安装系统 tab）：先检测越狱/RWX/空间，再按 URL 断点续传
     下载 Android 17 EROFS 镜像到 Documents（`ImageDownloader`，校验 0xE0F5E1E2）。
   - `RootView` 新增「安装系统」tab。

### 验证
- 199 单测全绿（新增 native_boot 2 个，native stub 修复后 9 个 native 测试通过）。
- iOS 静态库交叉编译成功，`_graft_native_boot` 符号已进 libgraft_core.a。
- 端到端原生执行闭环在 aarch64 实测通过（沙箱用地基验证，本轮不再反复定位）。

### 诚实结论（不粉饰）
- 已打通"iDroid 式地基"：guest 原生码真执行 + svc 用户态拦截 + 真实镜像重定位。
- **完整进桌面仍需**：多进程地址空间（fork/clone + 独立 VM）、binder Parcel、
  zygote→system_server→SurfaceFlinger、GPU 呈现。这是后续长期工程，本版不宣称进桌面。
- 用户在越狱 iPhone X 上点「启动 Android」可看到原生执行地基的真实测量值。

**CI**：`native-exec` job 在 xcode-27（Apple Silicon）跑端到端门禁；IPA 照常构建。

## 第三十八节（2026-12-12）：iDroid 式首次引导 + 真用户态 syscall 内核

**用户线索**：给出 iDroid 首次打开界面截图（欢迎页 → 开始 → 检查设备 → 下载 iOS 固件约10.8GB）。
要求 graft-ios 做成同样流程，并纠正：Android 侧用 LineageOS，镜像没那么大。

### 落地
1. **iDroid 式首次引导页**（`app/Graft/Views/WelcomeView.swift`）：
   - 全屏欢迎页「欢迎使用 Graft / 在这个 App 里原生运行 Android 17」。
   - 文案对齐 iDroid 截图：首次启动检查设备（越狱/JIT/RWX/空间）→ 下载 LineageOS 镜像 → 准备；只需一次，可离开 App。
   - 明确标注「LineageOS 约 1 GB（AOT 更小），远小于 iOS 10.8GB 固件」。
   - 绿色「开始」按钮 → `@AppStorage("graft.onboarded")` 置位 → 进入主界面并直接落到「安装系统」tab。
   - `GraftApp` 用 `onboarded` 状态在 WelcomeView / RootView 间切换；`RootView` 加 `initialTab` 参数。
2. **下载页/下载器文案统一 LineageOS**：SetupView 下载卡片、ImageDownloader 注释均改 LineageOS 24 / ~1GB。
3. **dispatcher 从假应答升级为真用户态内核**（`core/src/native_boot.rs`）：
   - 之前 `userspace_dispatch` 硬编码返回 42（只证明陷阱机制）。本轮真正应答
     `SYS_WRITE(64)`：guest 的 buf 是真实地址（guest VA==host VA），内核直接读取并捕获输出；
     另应答 `getpid/gettid/exit/exit_group`，其余返回 -ENOSYS。
   - guest 程序改为真调用 `write(1,"GRAFT\n",6)` 后 `ret`（汇编器生成机器码，TODO 内含字节）。
   - aarch64+qemu 端到端实测：`guest_retval=6, dispatch_calls=1, syscall_seen=64, guest_write="GRAFT\n"`。
   - report 加 `guest_write` 字段；Swift `NativeBootReport` 同步，`svcIntercepted` 判定改为 write 往返。

### 验证
- 200 单测全绿（新增 2 个 dispatcher 测试：真 write 字节捕获 + null frame 安全）。
- iOS 静态库含 `_graft_native_boot` 符号；aarch64 端到端 write 往返通过。
- Swift 文件大括号配平检查全 OK（本沙箱无 swiftc，未做真机编译）。

### 诚实结论（不变）
- 这是 iDroid 地基 + 首次引导体验，不是桌面。完整桌面仍需多进程地址空间、binder、zygote/system_server/SurfaceFlinger、GPU。

## 第三十九节（2026-12-12）：iDroid 五步引导向导（完整复刻）

**用户线索**：连发 5 张 iDroid 首次启动界面截图 —— 第1步设备检查 / 第2步图形 /
第3步后台运行 / 第4步 iOS 固件 / 第5步首次启动，每步「第 N 步，共 5 步」+ 绿色「下一步」。
用户要求 graft-ios 做成一样的引导。

### 落地（app/Graft/Views/WelcomeView.swift 重写为 5 步向导）
按 iDroid 结构逐项对齐，但每项用 graft-ios 的真实检测、镜像用 LineageOS：
1. **设备检查**：64位ARM（guest/host 同指令集）· 原生执行内核自检（真实 movz w0,#42）
   · 物理内存 · 可用存储（>1.5GB 判定）。
2. **图形**：GPU 绘制，MoltenVK→Metal 链路（engine.graphicsChain），A11+ GPU 可绘制。
3. **后台运行**：越狱无沙盒（jit.source）、RWX 运行时代码生成（jit.selfCheckPassed）。
4. **系统镜像**：LineageOS 24（Android 17），约 1GB（AOT 更小），直链断点续传下载 +
   EROFS 超级块校验，文案明确远小于 iOS 10.8GB 固件；下载期间可离开 App。
5. **首次启动**：说明建立应用注册/桌面、保持前台、返回手势/音量键、完整桌面仍在开发中。

- UI 复刻 iDroid 视觉：顶部「第 N 步，共 5 步」大标题、绿色勾选清单项（CheckRow）、
  底部「上一步 / 下一步」，第5步为「开始使用」。
- `RuntimeEngine` 加 `selfCheckNative` / `selfCheckDetail` 转发 JIT 自检，供第1/3步显示。
- `GraftApp` 用 `@AppStorage("graft.onboarded")` 控制：完成向导后进主界面并落到「安装系统」tab。

### 验证
- 7 个 Swift 文件括号配平全 OK；monoSmall 字体、DeviceGPUClass.unknown、CheckRow 引用合法。
- 本沙箱无 swiftc/xcodebuild，未做真机编译；CI（xcode-27）构建 IPA 时编译验证。
- Rust 侧不受影响，200 单测仍全绿（上一节实测）。

**诚实结论**：这是引导体验的忠实复刻，不改变"完整进桌面仍需长期工程"的结论。

## 第四十节（2026-12-12）：CI 构建阻塞根因修复 —— 真机 IPA 首次产出可测

**问题**：从 `2157f6b4`（引入 iDroid 原生执行）起连续 4 次 CI run 全部 failure，
且 `gh run view` 提示 "workflow file issue"、jobs 数为 0 —— 说明 workflow 根本没被解析，
任何 job 都没执行。这就是用户这几天一直拿不到新版本、测不到五步向导/原生地基的直接原因。

**根因（两个真实 bug）**：
1. `.github/workflows/build.yml` 的 `native-exec` job 第 79 行写成
   `working_directory: core`（下划线），GitHub Actions 只认 `working-directory`（连字符）。
   未知键导致整个 workflow YAML 解析失败 → 所有 job 不执行。
2. 同一 job 的门禁 `grep -q '^PASS: native execution path is live'` 与
   `native_exec_check` 真实输出 `PASS: native guest executed...` 不匹配，即便解析通过也会 fail。

**修复**：改键名为 `working-directory`；门禁改为匹配真实 PASS 行
（`^PASS(: native guest executed|: byte-level)`），保留 selfcheck=Some(42) 门禁。

**验证（推送 e0f2e17 后自动触发 run 48984403959）**：
- 3 个 job 全部 success：Rust core（210 单测 + iOS 静态库）、
  native-exec（Apple Silicon 真 RX 页执行）、Build IPA (trollstore)。
- native_exec.log 实测：`jit backend = Native, selfcheck = Some(42)` +
  `native guest: retval=43 dispatcher_calls=1 syscall_seen=0x123` + `PASS`。
- IPA 7.9MB 下载验证：主二进制含 `nativeBoot` 符号、LineageOS 24 文案、minOS 16.0，
  Mesa EGL/Gallium + MoltenVK 框架齐全。交付在 `output/Graft.ipa`。

**诚实结论**：这是首个真正构建成功、包含原生执行地基 + iDroid 五步引导的可装机 IPA。
装机方式：TrollStore 或越狱签名（palera1n）。完整进桌面仍需多进程地址空间、binder、
zygote/system_server/SurfaceFlinger、GPU 呈现 —— 本版不宣称已进桌面。

## 第四十一节（2026-12-12）：真机反馈 —— 图形库装载失败根因与修复

**真机反馈**：越狱 iPhone X / iOS 16.7 / TrollStore 装机后，"图形库装载"阶段红色失败：
libMoltenVK.dylib(缺失)、MesaEGL.framework(加载失败)、MesaGallium.framework(加载失败)。
底部 blocker「图形库缺失，客体无法获得 GPU 输出」，启动流水线卡在图形阶段。

**根因（一个路径错配引发三个失败）**：
- IPA 里 libMoltenVK.dylib 被 XcodeGen 拷到 bundle **根目录**（作为裸资源 .dylib），
  但 GraphicsLibraryProbe 期望 Frameworks/libMoltenVK.dylib → 报「缺失」。
- 更致命：MesaGallium 链接 `@rpath/libMoltenVK.dylib`，而 LD_RUNPATH 是
  `@executable_path/Frameworks` → 在 Frameworks/ 找不到 MoltenVK → MesaGallium dlopen 失败
  → MesaEGL 依赖 MesaGallium → 连带失败。

**修复**：
1. CI 打包前显式把 libMoltenVK.dylib 拷进 Graft.app/Frameworks/（根目录那份保留）；
   E1 校验改查 Frameworks/libMoltenVK.dylib。
2. GraphicsLibraryProbe 重写：按依赖顺序 dlopen（MoltenVK→MesaGallium→MesaEGL）、
   根目录/Frameworks 双候选路径、RTLD_GLOBAL、句柄保活（RTLD_LOCAL + 提前 dlclose 会
   让 @rpath 依赖失效）、对旧装机 bundle 运行时 best-effort 把根目录 dylib 拷进 Frameworks/。

**验证（run 48985895457，三 job 全绿）**：
- 新 IPA 9.3MB（比旧版 +1.4MB 正是 Frameworks/ 那份 MoltenVK 拷贝）。
- 实解包确认 Frameworks/libMoltenVK.dylib 存在，MesaGallium 的 @rpath 可解析；
  nativeBoot 符号、LineageOS 24 文案、native-exec 证明日志均在。交付 output/Graft.ipa。

**未变**：JIT 真机 selfcheck 仍未过（TrollStore 需在 App 里单独开 JIT 或调试器 attach），
但 JIT 是优化项、不阻断启动（解释器/块引擎可用）。完整进桌面仍需多进程 VM/binder/zygote/GPU。

## 第四十二节（2026-12-12）：澄清 iDroid 的"多进程/VM"到底指什么（读源码实证）

用户问：你说的 VM/binder/zygote，iDroid 需要吗？它怎么做到的？读 /tmp/iDroid 源码后诚实澄清。

### iDroid 的真实机制（docs/architecture.md + kernel/ 实证）
- **多进程 = 宿主 Linux 的 `fork()`**（kernel/proc.cpp:58 `::fork()`）。每个 iOS 进程就是一个
  真 Linux 进程，guest 的 fork()/posix_spawn() 直接翻译成宿主 fork。没有"自己写地址空间_vm"。
- **跨进程内核状态 = 一个 8GB 共享 mmap arena**（kernel/shm.cpp，memfd + MAP_SHARED），
  端口/消息/进程表/IOSurface 全放里面，各进程映射同一块虚拟地址。锁用 futex 实现。
- **syscall 拦截 = seccomp + 用户态 fast-svc 跳板**（kernel/entry.S）。guest 的 `svc #0x80`
  被改写成直接跳到用户态 trampoline（无 SIGSYS 往返），落到 ikernel 的 syscall 分发器。
- **IPC = Mach IPC（端口/权限/消息/MIG）**，因为 guest 是 iOS。**没有 binder**——binder 是
  Android 的，iDroid 的 guest 是 iOS，根本不需要 binder/zygote/system_server/SurfaceFlinger。
- **图形 = Metal→Vulkan→宿主 GPU**（reims-vgpu + metal2vulkan），无 GPU 时回退 CPU 帧缓冲。
- **桌面能进 = launchd 起 SpringBoard**，因为 iOS 的"桌面"就是 SpringBoard。

### 纠正我之前的表述
我此前反复说"进桌面还需多进程 VM、binder、zygote、SurfaceFlinger" —— **这套清单是 Android
用户态的需求，不是 iDroid 的需求**。iDroid 跑的是 iOS guest：它要的是 fork + 共享内存 + Mach
IPC + IOKit + dyld shared cache rebase，这些它用一个用户态 ikernel 全做了，所以能进桌面。

### 对 graft-ios 的真正含义
- iDroid 证明了"用户态内核 + 原生执行 + svc 拦截 + 真 fork 能进桌面"这条路可行。
- 关键差异在**宿主能力**：iDroid 宿主是 Android/Linux，fork/seccomp/futex/RWX/MAP_SHARED
  都是普通 App 可用的（lift 子进程限制即可）；iOS/XNU 上 fork 被禁、无 seccomp、RWX 需越狱。
- 越狱 iPhone X 补上了 fork/RWX 缺口（palera1n 无沙盒），所以 graft-ios 理论上能复刻 iDroid
  的 fork + 共享 arena + fast-svc 骨架；但 graft 的 guest 是 **Android**，需要的是 Linux ABI
  （binder/ashmem/zygote/SurfaceFlinger），这块 iDroid 源码不能直接抄（它实现的是 Mach/IOKit）。
- 结论：方向不是"自己写 VM"，而是"用户态内核 + 真 fork + 共享 arena + svc 跳板"，跟 iDroid
  同构。Android guest 的 binder/zygote 仍要自己做，但这是"模拟 Linux ABI"，不是"手写 VM"。

## 第四十三节（2026-12-12）：修复真机检测 —— iOS 上自检被编译期排除的致命 bug

用户断言："检测不到我的 JIT，也检测不到我的越狱，绝对有问题。" 查证后确认两个真 bug。

### Bug 1（致命）：JIT / native-boot 自检在 iOS 上被 #[cfg] 编译掉，恒返回不可用
- `core/src/jit.rs::execute_selfcheck()` 的 cfg 是 `all(aarch64, not(target_os="ios"))`，
  iOS 目标走另一个返回 None 的分支 → `jit::selfcheck()` 恒 Unavailable →
  Swift `JitSelfCheck.works=false` → UI 永远显示「JIT 不可用 / 运行时代码生成受限」。
  这不是真机测量，是编译期写死的假数据。
- `core/src/native_boot.rs::run_native_guest()` 同样被 `not(target_os="ios")` 排除，
  iOS 上点「启动 Android」跑的是返回 None 的 stub，report 里 selfcheck/guest 全是假值。
- **修复**：cfg 改为纯 `target_arch="aarch64"`（含 iOS）；MAP_ANON 按 `target_vendor="apple"`
  区分（apple=0x1000, linux=0x20）；jit.rs 用 W^X→RWX 双策略，native_boot 用 RWX→W^X
  双策略（越狱/rootless  Palmera1n/TrollStore 环境 RWX 直映射最可靠）。函数指针转换加 `as *const ()`。

### Bug 2：越狱检测只认 rootful 老路径，漏掉 palera1n rootless / TrollStore
- `JITManager.isJailbroken()` 原来只查 `/bin/bash`、`Cydia.app`、`MobileSubstrate.dylib`
  等 rootful 路径。palera1n 把所有东西放 `/var/jb/`，TrollStore 装在沙盒外但无这些文件 →
  检测恒 false → 越狱 iPhone X 被当成未越狱。
- **修复**：加入 `/var/jb/...` rootless 路径、Sileo、TrollStore 标记；再加两步主动探测：
  (a) 尝试在 `/tmp` 写文件（沙盒内 App 写不出去）；(b) `fork()` 子进程（iOS 沙盒禁止 fork）。
  任一成功即判为无沙盒/越狱。显式 `import Darwin` 提供 POSIX 符号。

### 验证
- host 210 单测全绿；iOS aarch64 交叉编译通过（真执行代码确认编进 libgraft_core.a）；
  qemu-aarch64 端到端 `Native, selfcheck=42` + `PASS` + write 往返不变。
- 真机行为由新 IPA 实测决定：这次 iOS 上会**真的执行**自检并把结果如实上报，
  不再有编译期假数据。沙箱无法模拟越狱 iOS，故不虚报真机数值。

### 诚实结论
用户两次关键判断（CI typo、图形库路径、这次检测假数据）都被源码证实。修复后真机会首次
给出真实 JIT/越狱检测结果。完整进桌面仍需长期工程，本版修的是"检测造假"这个信任问题。

## 第四十四节（2026-12-13）：接上执行链最后一环 —— 从镜像真执行 ELF

用户选「接执行链」。此前 guest 阶段跑写死的 6 字节 write("GRAFT\n") 自检桩，
`analyse_image` 只做静态链接+数 svc 点，**从不执行镜像里的程序**。

### 已实证打通（example image_native_exec + native_boot_probe_check，qemu aarch64 PASS）
- 内置镜像的 /system/bin/hello 是**真 ELF**（1000B, ET_EXEC, entry=0x400078, 2 个 svc）。
- 完整链路：EROFS 读 ELF → mmap 到 guest VA（失败则任意地址 + delta 平移，
  svc patch/stub 分支均 PC-relative 故平移安全）→ native::plan patch 2 个 svc →
  跳真实 entry → guest write svc → userspace_dispatch 真实捕获 "hello\n" →
  exit svc 的 stub tail 重定向到 ret 哨兵（真内核 exit 不返回）→ 干净返回宿主。
- App 真实调用路径 `native_boot_probe()` 实测：ok=true, image_executed=true,
  image_output="hello\n"。这是地基自检之外的**真执行**。

### 代码改动
- native_boot.rs：新增 run_image_native()（aarch64 真执行 + 非 aarch64 stub）；
  NativeBootReport 加 image_executed/image_output 字段；probe 加 Stage 3 并把
  exec_ok 纳入 ok 判据；reason 改为「执行链已打通…」。
- GraftFFI.swift：NativeBootReport 加 image_executed/image_output + imageProgramExecuted。
- BootCoordinator.swift：guest 阶段展示镜像真执行结果与输出。
- CI native-exec job：新增 image exec 门禁（native_boot_probe_check + grep image_executed）。
- example image_native_exec.rs / native_boot_probe_check.rs 作为可复现证据。

### 验证
- host 210 单测全绿；iOS aarch64 交叉编译通过（真执行代码编进 libgraft_core.a）；
  qemu aarch64 端到端 probe：image_executed=true, image_output="hello\n", PASS。

### 诚实边界
执行的是镜像里真实存在的 hello 桩程序，**不是 init**——内置镜像只有 16KB，
/system/bin 只有 hello/sh，没有 init/zygote/system_server。真镜像（LineageOS 24
Android 17，1.53GiB，直链见上）是完整 OTA zip（payload.bin），要打进去需解包且
App 仍无 binder/zygote/GPU 编排。本版证明「镜像程序能被原生执行 + syscall 用户态应答」
这条执行链成立，是通向桌面的必要非充分条件。不宣称进桌面。

## 第四十五节（2026-12-13）：执行链在 Apple 平台的最后一道坎 —— W^X vs 裸 RWX

第一版 image exec 门禁在 Apple Silicon CI 连续两次 `image_executed=false`，而自检桩
（run_native_guest）却能通过（guest_write="GRAFT\n"）。两者都 mmap，差异定位为：
自检桩是 RW mmap→写入→mprotect RX（W^X）；image 执行第一版只试裸 RWX mmap，
**Apple 平台（ hardened runtime / AMFI）拒绝裸 RWX**，故失败。

修复：run_image_native 改成 W^X（RW 映射→填代码+stub→mprotect RX→跳 entry），
与自检桩一致。CI run 49049900888 三 job 全绿，image exec 门禁实测
`image_executed=true image_output="hello\n"`，Apple Silicon 真 RX 页通过。
这同时保证越狱 iPhone X 走同一条可靠路径。

交付 output/Graft.ipa（9.3MB）+ native_exec.log。诚实边界不变：执行的是 16KB 占位镜像里的
hello 桩，非 init；完整桌面仍需真 1.5GB 镜像 + binder/zygote/GPU。

## 第四十六节（2026-12-13）：真 GSI 镜像落地验证 —— 从 hello 桩到真 init 的精确卡点

用户指出 GitHub 有真镜像，要求用 23.2（Android 16，kernel<7.0 无 GSI 版本）。
查证：LineageOS 24/Android17/kernel6.12 只有整机 ROM，**没有 GSI**；GSI 是纯 system
分区不含内核。GitHub `MisterZtr/LineageOS_gsi` 最新 EROFS GSI 就是 23.2/VANILLA，
直链 sourceforge（991MB .7z → 1.78GB .img）。

### 实测进展（沙箱全验证，非推测）
- 真镜像下载成功：`LineageOS-23.2-20260524-VANILLA-EROFS-GSI.img` 1,782,611,968B，
  EROFS magic @1024 = 0xe0f5e1e2 ✓，8625 文件（7758 正则/344 symlink）。
- 真 `/system/bin/init` 找到：2,725,064B，ET_DYN，entry=0x70000，**19 个 DT_NEEDED**
  （libcutils/libfs_mgr/libselinux/libc++/libc.so...）。
- 链接失败根因链（逐层定位）：
  1. `/system/lib64/libc.so` 等是 **46 字节 symlink** → `/apex/com.android.runtime/lib64/bionic/libc.so`。
     项目 EROFS reader 无 symlink 跟随 → 把链接目标文本当 ELF → Elf(TooShort)。
  2. 真 bionic 库（libc.so 1.26MB）在 `com.android.runtime.apex` 内，APEX 是 ZIP，
     里面 `apex_payload.img` 是 **ext2/ext4**（magic 0x53ef），不是 EROFS。
     项目 reader 只支持 EROFS → 读不到。用 debugfs 成功提取真 libc.so/libm.so/libdl.so。
  3. 补齐 APEX bionic 后链接推进到 `Unmapped(18)`——主程序 init 重定位阶段
     （2321 relocs: 2250 RELATIVE + 33 ABS64 + 38 GLOB_DAT），符号多为 libc++ 的
     `__cxa_pure_virtual`/`__shared_weak_count`；系符号解析/IFUNC 缺口。

### 决定性距离（量化）
- **native 路径 dispatcher 只有 5 个 syscall**（write/getpid/gettid/exit/exit_group）。
- **解释器有 76 个完整 syscall**，含 init 启动必需的全部：
  openat/read/mmap/mount/binder(49处)/epoll/futex/clone/execve/ioctl/prctl/socket/getrandom。
- 结论：真 init 即使链接成功、跳进 entry，第一条 openat/mount/binder 就 -ENOSYS 死。
  从 hello 桩到 Launcher 桌面的真实距离 = 补齐 native 路径的动态链接 + 76 syscall，
  或改用解释器执行真 ELF（解释器已具备 syscall 但不走 native RX 页）。
  这是数周工程量，非单晚可达；不宣称进桌面。

### 本轮新增可复现工具（core/examples）
- link_real_init.rs：从真镜像链接 init（报 TooShort）。
- link_real_init2.rs： Hybrid provider（APEX 目录补 bionic）链接（报 Unmapped(18)）。
- extract_apex.rs：从 EROFS 按路径提取任意文件（提取出 13MB runtime.apex）。
真镜像留在 /tmp/gsi/（沙箱内，非交付）。
