pub mod context;
pub mod processor;
// 注：早期那套 PELT 风格的负载追踪/负载均衡（TaskLoadTracker/load_balance）已被
// work-stealing 调度彻底取代，相关死代码文件已移除，调度逻辑统一收敛到 executor 与本模块。

// 便捷再导出：抢占检查入口
pub use processor::check_preempt;
