# LA Phase1 暖盘来源与恢复说明

基线暖盘 SHA-256：
`989f322fb66910fef208ef8b5394596bff3a63c316b5c9eb45a990f6c7d55def`。

它由公开压缩盘
`cc175200c62f1c6a8b5084c02bf1de6d2b40431ce5c0138fddfe4c71714b23fd`
和基线 kernel
`a270e4c85257a32c624112be191373d64330daa51b7d07e2ccb10ba9f52ad5cc`
从零生成。`phase1.normalized.log` 记录了 `PHASE1_WARM_PREP_BEGIN`、
446 工具构建和唯一的 `PHASE1_WARM_READY`。

原宿主脚本在 smoke 已经满足客体认证条件后以状态 1 退出，因此保留
`result.failed-before-finalize.meta`，没有把宿主断言伪装成一次干净成功。恢复动作没有
在半成品上继续编译，也没有执行 fsck；它只依据已经落盘的母盘和 smoke 日志重新检查：

- `PHASE1_WARM_REUSE compiling=0`；
- `PHASE2_TOOL_EXEC_OK`；
- `cargo xtask arceos build` 已进入真实 `axbuild`；
- smoke 中没有 panic；
- 母盘、公开盘、kernel 和注入脚本哈希闭合。

满足上述条件后才把母盘改为只读，并写入 `result.meta`、`warm.meta` 的
`recovered_from_host_assertion=1`。因此该哈希是本次基线的历史身份；仓库中的新脚本会
从公开盘生成语义等价的新暖盘，不承诺文件系统自由空间、时间戳等非语义字节完全相同。
