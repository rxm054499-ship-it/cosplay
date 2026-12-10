//! 信号聚合器：多策略 Signal → 每笔独立入场候选 + 叠重力 buff。
//!
//! 设计原则（Q1 决策：都开）：
//! - 同币种同方向多 Signal → **全部保留**（多笔独立入场，各自算仓位）
//! - 同币种反方向 Signal → **全部保留**（双向持仓由交易所 pos_mode 支持）
//! - 同一 source 同方向同价位多 Signal → 去重，只留置信度最高的
//! - 重力 buff 叠 stack_weight（不独立入场，持续到入场，次数上限由调用方传入）
//!
//! 职责极简：去重 + 叠 buff，不做方向冲突裁决。

use crate::types::{Side, Signal};

/// 聚合结果——直接喂给 PositionSizer，每笔独立算仓位。
#[derive(Debug, Clone)]
pub struct AggregatedSignals {
    /// 每笔都是独立入场候选（含已叠加的 gravity buff）。
    pub entries: Vec<Signal>,
    /// 本 tick 实际消耗了几次 gravity buff（0 = 没用）。
    /// 调用方（orchestrator）用它累计 gravity_entries_used 持久化。
    pub gravity_consumed: i64,
}

/// 聚合入口。
///
/// # Arguments
/// * `signals` — 各策略输出的原始 Signal
/// * `gravity_buff` — 重力 buff 乘数（1.0 = 无 buff；1.5 / 2.0 = 激活）
/// * `gravity_remaining` — 本小时还剩几笔入场能叠 buff（0 = 停止叠加）
///
/// Q3 设计：重力 buff 激活后持续到入场，但**本小时内最多 2 笔入场**能用到 buff。
/// 第一个 `gravity_remaining` 笔 Signal 会乘 gravity_buff，后续只乘 1.0。
pub fn aggregate(
    signals: Vec<Signal>,
    gravity_buff: f64,
    gravity_remaining: i64,
) -> AggregatedSignals {
    let mut entries: Vec<Signal> = Vec::new();
    let mut gravity_used: i64 = 0;

    for mut sig in signals {
        // ---- 同一 source + 同币种 + 同方向 + 近似价位 → 去重 ----
        let dup = entries.iter().any(|e| {
            e.symbol == sig.symbol
                && e.side == sig.side
                && e.source == sig.source
                && match (e.entry_price, sig.entry_price) {
                    (Some(a), Some(b)) => (a - b).abs() / b.max(1e-9) < 0.001,
                    (None, None) => true,
                    _ => false,
                }
        });
        if dup {
            // 去重时保留 confidence 更高的那个（如果当前 sig 更高，替换）
            let replaced = entries.iter_mut().any(|existing| {
                existing.symbol == sig.symbol
                    && existing.side == sig.side
                    && existing.source == sig.source
                    && match (existing.entry_price, sig.entry_price) {
                        (Some(a), Some(b)) => (a - b).abs() / b.max(1e-9) < 0.001,
                        (None, None) => true,
                        _ => false,
                    }
                    && sig.confidence > existing.confidence
            });
            if replaced {
                continue; // 已在上面替换，这里不重复 push
            }
            continue; // 重复（当前 sig confidence ≤ 已有），跳过
        }

        // ---- 叠重力 buff（只给前 gravity_remaining 笔）----
        if gravity_buff > 1.0 && gravity_remaining > 0 && gravity_used < gravity_remaining {
            sig.stack_weight *= gravity_buff;
            gravity_used += 1;
        }

        entries.push(sig);
    }

    AggregatedSignals { entries, gravity_consumed: gravity_used }
}
