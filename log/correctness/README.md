# 正确性问题原始证据

| 文件 | 内容 |
|---|---|
| `official-rv-pagefault-panic.log` | 官方 RV 用户 SEGV 后的内核页错误现场 |
| `official-la-pagefault-panic.log` | 官方 LA 对应页错误现场 |
| `la-threadset-panic.log` | `ThreadSet::remove_already_not_alive` 决定性 Panic |
| `official-rv-loader-failure.log` | RV 编译成功、动态加载器路径失败 |
| `official-la-hwcap-failure.log` | LA 编译成功、产物启动报告 unaligned HWCAP |
| `hwcap-check-disasm.txt` | HWCAP 修复后的反汇编复核 |
| `hwcap-check-readelf.txt` | 修复后的 ELF/符号复核 |

这些记录用于解释正确性根因，不能将其中带诊断输出版本的墙钟与正式静默结果比较。
