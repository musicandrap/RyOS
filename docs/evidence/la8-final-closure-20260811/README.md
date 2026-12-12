# LA8 最终闭环证据说明

这里仅归档可审计的文本证据：完整串口日志、资源曲线、运行元数据、结果元数据与哈希清单。串口日志只做了 CRLF/行尾空白规范化与下述公开密钥指纹脱敏，marker、数值和判定内容不变。可重建的运行盘、内核、ELF、插件和容器产物不进入 Git。

五个目录分别承担不同证据职责：

- `la8-final-closure-noplugin-20260811-iofix-202427`：LTP process 指定 7 项与双 libc 的 libcbench。该组合后续项目失败，不把整批称为 PASS。
- `la8-final-closure-recovery2-noplugin-20260811-204902`：fio、双 libc BusyBox 55 项、双 libc Lua 9 项。该组合后来在 Git 前置条件处中断，不把整批称为 PASS。
- `la8-github-hosted-push-noplugin-20260811-213638`：GitHub 外部托管仓库真实 push、远端校验、fresh clone、远端分支删除的闭合 PASS。
- `la8-arceos-fresh-final-noplugin-20260811-221152`：fresh ArceOS 构建及最终 ELF/BIN 哈希。该轮嵌套 QEMU 未通过，因此仅作为构建证据。
- `la8-arceos-direct-qemu-ovmf202508-noplugin-20260811-230333`：固定 fresh BIN 与 EDK2 后的嵌套 QEMU `Hello, world!` 闭合 PASS。

GitHub 日志中的宿主公开密钥指纹已脱敏；仓库没有私钥、agent socket、访问令牌或密码。所有结论以各项精确 marker、严格 oracle 与报告中的交叉证据为准，不能只根据目录名或容器退出状态推断。
