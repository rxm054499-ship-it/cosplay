//! bigbi_rust：交易决策核心。唯一入口 orchestrator::calc_orders。
//! 铁律：本 crate 不做任何网络 I/O；输入必须是完整状态快照。
//!
//! ACZ 已移除；当前无启用策略，新策略接入前不会产生任何委托。

pub mod backtest;
pub mod entry;
pub mod exit;
pub mod features;
pub mod ladder;
pub mod management;
pub mod position_sizer;
pub mod signal_aggregator;
pub mod micro;
pub mod orchestrator;
pub mod range_watch;
pub mod regime;
pub mod risk;
pub mod strategy;
pub mod structure;
pub mod types;

use pyo3::prelude::*;

/// Python 边界：快照 JSON 字符串 -> 订单意图 JSON 字符串。
/// 反序列化失败即报错（绝不填默认值，见 error_contract.md）。
#[pyfunction]
fn calc_orders(snapshot_json: &str) -> PyResult<String> {
    let snapshot: types::StateSnapshot = serde_json::from_str(snapshot_json)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("invalid snapshot: {e}")))?;
    let intents = orchestrator::calc_orders(&snapshot)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
    serde_json::to_string(&intents)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
}

/// Python 边界：与 calc_orders 同口径，额外返回 trace（orders + trace）。
#[pyfunction]
fn calc_orders_traced(snapshot_json: &str) -> PyResult<String> {
    let snapshot: types::StateSnapshot = serde_json::from_str(snapshot_json)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("invalid snapshot: {e}")))?;
    let mut trace = Vec::new();
    let intents = orchestrator::calc_orders_traced(&snapshot, &mut trace)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
    let payload = serde_json::json!({"orders": intents, "trace": trace});
    serde_json::to_string(&payload)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
}

/// Python 边界：只读策略诊断 JSON。当前无策略时返回空列表。
#[pyfunction]
fn strategy_diagnostics(snapshot_json: &str) -> PyResult<String> {
    let snapshot: types::StateSnapshot = serde_json::from_str(snapshot_json)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("invalid snapshot: {e}")))?;
    let rows = orchestrator::diagnostics(&snapshot)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
    serde_json::to_string(&rows)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
}

/// Python 边界：只读周期结算 JSON。当前无策略时返回空列表。
#[pyfunction]
fn settlement_diagnostics(snapshot_json: &str, anchor_ms: i64) -> PyResult<String> {
    let snapshot: types::StateSnapshot = serde_json::from_str(snapshot_json)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("invalid snapshot: {e}")))?;
    let rows = orchestrator::settlement_diagnostics(&snapshot, anchor_ms)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
    serde_json::to_string(&rows)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
}

/// Python 边界：回测输入 JSON（K线/参数/区间）-> 回测结果 JSON。
#[pyfunction]
fn run_backtest(input_json: &str) -> PyResult<String> {
    let input: backtest::BacktestInput = serde_json::from_str(input_json).map_err(|e| {
        pyo3::exceptions::PyValueError::new_err(format!("invalid backtest input: {e}"))
    })?;
    let out = backtest::run(&input)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?;
    serde_json::to_string(&out)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
}

/// Python 边界：range_watch 单币分类。
///
/// 输入：bars_json = 已收盘 1H K 线数组（复用 Candle 结构：ts_ms/open/high/low/close/volume）；
///       params_json = RangeWatchParams JSON；
///       lever = 币种最大交易所杠杆；
///       last_price = 锚定现价 P0（None/null 时用最后一根 K 线收盘价）。
/// 输出：RangeWatchResult JSON。
#[pyfunction]
#[pyo3(signature = (bars_json, params_json, lever, last_price=None))]
fn rw_classify_market(
    bars_json: &str,
    params_json: &str,
    lever: f64,
    last_price: Option<f64>,
) -> PyResult<String> {
    let bars: Vec<types::Candle> = serde_json::from_str(bars_json)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("invalid bars: {e}")))?;
    let params: range_watch::RangeWatchParams = serde_json::from_str(params_json)
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("invalid params: {e}")))?;
    let result = range_watch::classify_market(&bars, &params, lever, last_price);
    serde_json::to_string(&result)
        .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))
}

#[pymodule]
fn bigbi_rust(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(calc_orders, m)?)?;
    m.add_function(wrap_pyfunction!(calc_orders_traced, m)?)?;
    m.add_function(wrap_pyfunction!(strategy_diagnostics, m)?)?;
    m.add_function(wrap_pyfunction!(settlement_diagnostics, m)?)?;
    m.add_function(wrap_pyfunction!(run_backtest, m)?)?;
    m.add_function(wrap_pyfunction!(rw_classify_market, m)?)?;
    Ok(())
}
