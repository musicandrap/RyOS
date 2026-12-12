# 工具路径迁移说明

QEMU 插件与复现脚本已迁移到
[`tools/qemu-plugin/`](../../tools/qemu-plugin/README.md)。

本目录只保留这一重定向，避免旧文档或历史记录中的 `log/reproduce/` 路径失去解释。
运行新实验时请使用统一入口：

```bash
./tools/qemu-plugin/ryos-qemu-profile.sh --help
```
