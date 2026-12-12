# RV Phase2 证据来源

主运行来自本地只读归档：

```text
测试日志/rv-phase2-current/rv-phase2-plugin-0ccb8a1-20260728-0649/
```

`common3-vs-latest-analysis.md` 来自：

```text
测试日志/rv-phase2-current/common3-vs-latest-plugin-analysis-20260728.md
```

仓库化时不改动本地原件。`qemu.log` 只将 `CRLF` 规范化为 `LF`，其他文件为
逐字节副本。

| 文件 | 处理 | 本地原件 SHA-256 | 仓库副本 SHA-256 |
|---|---|---|---|
| `qemu.log` | `CRLF -> LF` | `95fab4415745c3c10900b480a77d3cf4c5d9ec4eea27a810bd4d2f830fd42dd1` | `458e0e640a50cf59ecf0973dac0963c9929572641ed9a445e20670bdfa2e6de2` |
| `plugin-summary.txt` | 字节不变 | `039af6213f997ac7b219f8bef9c61835c40786b98186153210470f30fa28e437` | `039af6213f997ac7b219f8bef9c61835c40786b98186153210470f30fa28e437` |
| `plugin-symbols.txt` | 字节不变 | `9c89498fbbf146efccedb9ef187a4b11a7c410b5890582f66ea2a020b019ee1a` | `9c89498fbbf146efccedb9ef187a4b11a7c410b5890582f66ea2a020b019ee1a` |
| `run.meta` | 字节不变 | `1b55a3835631c86fc1816efeb101f69f37adaa34691e034e6105897561f2841a` | `1b55a3835631c86fc1816efeb101f69f37adaa34691e034e6105897561f2841a` |
| `common3-vs-latest-analysis.md` | 字不变 | `1c8b58177aa2f827ea215d1d7e6e4011e2cbc91a9ef8b3dc05cf5641e865e599` | `1c8b58177aa2f827ea215d1d7e6e4011e2cbc91a9ef8b3dc05cf5641e865e599` |
