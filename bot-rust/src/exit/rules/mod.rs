//! 锁盈规则子模块：R9 定时保本锁 + R10 跨 slice 事件驱动半锁盈。
//!
//! 当前只有 lock_profit 一个文件，所以 mod.rs 非常薄——
//! 直接 re-export，避免在 exit/mod.rs 里写完整路径。

pub mod lock_profit;
