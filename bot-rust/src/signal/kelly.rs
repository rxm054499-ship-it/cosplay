//! 凯利联合增幅：同向多信号 → 联合胜率 → 凯利 f* → 仓位增幅。
//!
//! 历史胜率/盈亏比由 Python 启动脚本（`bigbi.signal_stats`）用 Rust 回测回放历史行情统计，
//! 经 `StateSnapshot.source_stats` 只读传入；Rust 不自己造统计，也不对缺失样本填默认值。
//!
//! 公式：
//! - 独立信号联合胜率：logit(p) = Σ logit(pᵢ)（等价贝叶斯独立联合，避免 p→0/1 溢出）
//! - 凯利最优下注比例：f* = p − (1−p)/b
//! - 仓位增幅：size_mult = clamp(1 + k·f*, 1.0, cap)
//!
//! 没有任何一源达到 [`MIN_SAMPLES`] 时返回 1.0（不增幅），绝不拿默认胜率糊弄。

use std::collections::HashMap;

use crate::types::{Signal, Side};

/// 单个信号源的最少历史样本数；不足视为「没有统计」，不参与联合。
pub const MIN_SAMPLES: i64 = 20;
/// 凯利折减系数（半凯利）：估计误差会放大满凯利的下注比例。
pub const KELLY_FRACTION: f64 = 0.5;
/// 单笔仓位最大增幅（1.0 = 不增幅）。
pub const SIZE_CAP: f64 = 2.0;

fn logit(p: f64) -> f64 {
    let p = p.clamp(1e-4, 1.0 - 1e-4);
    (p / (1.0 - p)).ln()
}

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

/// 独立信号的联合胜率：log-odds 相加（等价贝叶斯独立联合）。
pub fn joint_win_rate(ps: &[f64]) -> f64 {
    if ps.is_empty() {
        return 0.0;
    }
    sigmoid(ps.iter().map(|p| logit(*p)).sum())
}

/// 一源可用统计（胜率 / 盈亏比）。
#[derive(Debug, Clone, Copy)]
pub struct SourceEdge {
    pub win_rate: f64,
    pub payoff: f64,
}

/// 挑出有足够样本的源（顺序按 `sources` 去重后的首次出现）。
fn edges(sources: &[String], stats: &HashMap<String, (f64, f64, i64)>) -> Vec<SourceEdge> {
    let mut seen: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    for source in sources {
        if seen.contains(&source.as_str()) {
            continue;
        }
        seen.push(source.as_str());
        let Some((win_rate, payoff, samples)) = stats.get(source) else {
            continue;
        };
        if *samples < MIN_SAMPLES || !(*win_rate > 0.0 && *win_rate < 1.0) || !(*payoff > 0.0) {
            continue;
        }
        out.push(SourceEdge {
            win_rate: *win_rate,
            payoff: *payoff,
        });
    }
    out
}

/// 多源联合凯利：返回 (联合胜率, 满凯利 f*, 参与源数)；没有可用样本时 None。
///
/// 盈亏比取各源算术平均（本节只做增幅，不做精确赔率建模）。
pub fn joint_kelly(
    sources: &[String],
    stats: &HashMap<String, (f64, f64, i64)>,
) -> Option<(f64, f64, usize)> {
    let usable = edges(sources, stats);
    if usable.is_empty() {
        return None;
    }
    let ps: Vec<f64> = usable.iter().map(|edge| edge.win_rate).collect();
    let p = joint_win_rate(&ps);
    let b = (usable.iter().map(|edge| edge.payoff).sum::<f64>() / usable.len() as f64).max(1.0);
    let q = 1.0 - p;
    let f_star = ((p * b - q) / b).max(0.0);
    Some((p, f_star, usable.len()))
}

/// 仓位增幅：1 + k·f*，夹在 [1.0, SIZE_CAP]；无统计 → 1.0。
pub fn size_mult(sources: &[String], stats: &HashMap<String, (f64, f64, i64)>) -> f64 {
    match joint_kelly(sources, stats) {
        Some((_, f_star, _)) => (1.0 + KELLY_FRACTION * f_star).clamp(1.0, SIZE_CAP),
        None => 1.0,
    }
}

/// 对同 `(symbol, side)` 的多条入场信号统一算增幅，乘进各自 `stack_weight`。
///
/// 每笔信号仍是独立入场（两笔都开），增幅只影响各自的仓位大小。
/// 返回 trace 记录：(symbol, 参与联合的源数, 增幅)，按 symbol 排序保证确定性。
pub fn apply(
    entries: &mut [Signal],
    stats: &HashMap<String, (f64, f64, i64)>,
) -> Vec<(String, usize, f64)> {
    let mut groups: HashMap<(String, Side), Vec<usize>> = HashMap::new();
    for (idx, sig) in entries.iter().enumerate() {
        groups
            .entry((sig.symbol.clone(), sig.side))
            .or_default()
            .push(idx);
    }

    let mut boosts: Vec<(String, usize, f64)> = Vec::new();
    for ((symbol, _), idxs) in groups {
        let mut sources: Vec<String> = Vec::new();
        for &idx in &idxs {
            let source = entries[idx].source.clone();
            if !sources.contains(&source) {
                sources.push(source);
            }
        }
        let mult = size_mult(&sources, stats);
        if mult <= 1.0 + 1e-9 {
            continue;
        }
        for &idx in &idxs {
            entries[idx].stack_weight *= mult;
        }
        boosts.push((symbol, edges(&sources, stats).len(), mult));
    }
    boosts.sort_by(|a, b| a.0.cmp(&b.0));
    boosts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(rows: &[(&str, f64, f64, i64)]) -> HashMap<String, (f64, f64, i64)> {
        rows.iter()
            .map(|(key, win, payoff, samples)| (key.to_string(), (*win, *payoff, *samples)))
            .collect()
    }

    fn signal(symbol: &str, side: Side, source: &str) -> Signal {
        Signal {
            symbol: symbol.to_string(),
            side,
            entry_price: Some(100.0),
            stop_loss: None,
            take_profit: None,
            confidence: 0.7,
            source: source.to_string(),
            reason: "test".into(),
            ts_ms: 0,
            stack_weight: 1.0,
        }
    }

    #[test]
    fn joint_win_rate_matches_bayes() {
        assert!((joint_win_rate(&[0.5]) - 0.5).abs() < 1e-9);
        assert!((joint_win_rate(&[0.5, 0.5]) - 0.5).abs() < 1e-9);
        assert!((joint_win_rate(&[0.6, 0.5]) - 0.6).abs() < 1e-9);
        assert!((joint_win_rate(&[0.5, 0.5, 0.5]) - 0.5).abs() < 1e-9);
        // 两个 0.6 的独立信号联合应高于单源。
        assert!(joint_win_rate(&[0.6, 0.6]) > 0.6);
    }

    #[test]
    fn no_stats_means_no_boost() {
        let empty = HashMap::new();
        assert!((size_mult(&["btp1".to_string()], &empty) - 1.0).abs() < 1e-12);
        // 样本不足同样不增幅。
        let thin = stats(&[("btp1", 0.7, 3.0, MIN_SAMPLES - 1)]);
        assert!((size_mult(&["btp1".to_string()], &thin) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn positive_edge_boosts_within_cap() {
        let full = stats(&[("btp1", 0.6, 2.0, 100)]);
        let mult = size_mult(&["btp1".to_string()], &full);
        // f* = 0.6 − 0.4/2 = 0.4 → 1 + 0.5×0.4 = 1.2
        assert!((mult - 1.2).abs() < 1e-9);

        let huge = stats(&[("btp1", 0.95, 10.0, 1000)]);
        assert!(size_mult(&["btp1".to_string()], &huge) <= SIZE_CAP + 1e-12);
    }

    #[test]
    fn negative_edge_is_not_boosted() {
        let bad = stats(&[("btp1", 0.3, 1.2, 100)]);
        assert!((size_mult(&["btp1".to_string()], &bad) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn apply_boosts_both_entries_and_keeps_gravity_buff() {
        let mut entries = vec![
            signal("BTC", Side::Long, "btp1"),
            signal("BTC", Side::Long, "btp2"),
            signal("ETH", Side::Long, "btp1"),
        ];
        entries[0].stack_weight = 1.5; // 重力 buff
        let table = stats(&[("btp1", 0.6, 2.0, 100), ("btp2", 0.55, 2.0, 100)]);

        let boosts = apply(&mut entries, &table);
        assert_eq!(boosts.len(), 2);
        let btc = boosts.iter().find(|row| row.0 == "BTC").unwrap();
        assert_eq!(btc.1, 2); // btp1 + btp2 一起参与联合
        assert!(btc.2 > 1.0);
        // 同组两笔增幅相同；btp1 保留重力 buff。
        assert!(entries[1].stack_weight > 1.0);
        assert!((entries[0].stack_weight - 1.5 * btc.2).abs() < 1e-9);
        assert!((entries[1].stack_weight - btc.2).abs() < 1e-9);
        // ETH 单源同样按 btp1 统计增幅。
        assert!(entries[2].stack_weight > 1.0);
    }
}
