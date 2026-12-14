//! BTP1 v6.0 离场 —— 本策略不做主动离场管理。
//!
//! 职责分工（AGENTS.md §1 分层）：
//!
//! - **入场时一次性下发 SL/TP**：由 `crate::strategy::mod::default_exit_orders`
//!   在 `position_sizer` 拼单时生成 `<source>_sl` / `<source>_tp`（algo_sl / algo_tp）。
//! - **止损来源唯一**：前箱 fib500（见 `entry.rs` 的 `fib_levels`）。
//! - **止盈唯一**：2R（`entry ± 2 × |entry − stop|`）。
//! - **后续跟踪全部交给 Exit Governor**（`crate::exit`）：
//!     - R1 只收紧不放开；
//!     - R2 保本锁（浮盈 ≥ 1.2R + 持仓 ≥ 8min → 止损抬到 entry）；
//!     - R6 同 tick 去重；
//!     - R8 孤儿单清理（只撤 `exit_*` 前缀，不动 `btp1_sl` / `btp1_tp`）。
//!
//! 本文件仅作目录占位，确保 `strategy/btp1/` 结构与 BTP2 对齐，
//! **不包含任何 reduce_only 生成逻辑**。未来如需 BTP1 专属离场分支
//! （例如针对本策略的特殊止损口径），在 `mod.rs::calc_symbol` 内新增调用点即可，
//! 但必须遵守"不得跨策略接管对方仓位"的铁律。
