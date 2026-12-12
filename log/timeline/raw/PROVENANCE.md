# 早期原始输出来源

源根目录为本地只读归档 `/Users/chen/Desktop/工作空间/测试日志`。复制过程不改动
该目录。仓库副本只对文本行结束做确定性规范化：将字节序列 `0d 0a`
转为 `0a`，独立的 `0d` 不变。

复核方法：

```bash
perl -0777 -pe 's/\r\n/\n/g' "/Users/chen/Desktop/工作空间/测试日志/<file>" \
  | shasum -a 256
shasum -a 256 "log/timeline/raw/<file>"
```

| 文件 | 处理 | 本地原件 SHA-256 | 仓库副本 SHA-256 |
|---|---|---|---|
| `2026-07-21-rv-full-official.log` | `CRLF -> LF` | `c92a8a6d16cffb396660a5daaa27ef5251c186ae8dbe70565b148f2b3d744090` | `2466239e00537dfe3e32b978c7f6ba23b167e22b73dec46babd757d1eaee1aa7` |
| `2026-07-21-rv-full-timing.log` | 字节不变 | `7f28ef6defacb28b47889f0726de5c3c8ab1323c9ebb53d5ee3f02b1707f2d50` | `7f28ef6defacb28b47889f0726de5c3c8ab1323c9ebb53d5ee3f02b1707f2d50` |
| `2026-07-22-perf-v10-rv-full.log` | `CRLF -> LF` | `6cc1fcf2324b6bb29fdd003be181299f85dd82a856d35d3c1d69f155163070fb` | `754745c868fb873523ffc11e64ca6ea25798b3af0dcc9c804489fde05810e010` |
| `2026-07-22-perf-v19-rv-to100.log` | `CRLF -> LF` | `e4283e5b7863bb90c4993cc503e97c339f63e082d1a246a725152290042eefe6` | `a957ca31975d1a30e397c34a252aeb9138401274fb2a23211cc4d7a74aca6496` |
| `2026-07-22-perfdiag-v20-rv-full.log` | `CRLF -> LF` | `34b8e1096d46325a257085d2def13e86fb6fdb9719efe69884a360c4d9384145` | `75e6402e0d6fa7f0b76332838d8d37dcc97d1566e2dc13ec4bc8df2d3579c6c6` |
| `2026-07-22-perfdiag-v4c-rv-run.log` | `CRLF -> LF` | `858c7419390d4d72f2a256d8a11030b6597f6520c2773ec05b1164ce0f199402` | `563077eb9d32b711b67c2324f6364e9d5a788984cb1ecae71d68d1d5da2ec596` |
| `2026-07-22-perfdiag-v5-rv-run.log` | `CRLF -> LF` | `8103f54657936287d348eff7f0e16b856e12f06335d6b86bc2134a9a8f9a0270` | `1d5b588c5d3acfa79239220ca67599d98addeef4f77b66364a62e345658e8999` |
| `2026-07-22-perfdiag-v6-rv-run.log` | `CRLF -> LF` | `5ae6cfd4a497feb6710eb80330020c0ea7c7009eeabf5a3e3c9a858e50f7434d` | `eb3e3a034f9d4ada48f27abd350017fab1cdf7788dddbfbcbfba34cfd1ebe5f5` |
