# 阻力带 · 伪马丁加仓策略（实施设计稿）

> 状态：**设计稿，未实现**。上一版 ACZ 已从代码、配置与文档中移除。
> 术语约定：本文统一使用“**阻力带**”。**不再使用“旗杆 / Pole / 旗形”**等称呼；需要描述趋势时，直接说“上升趋势 / 下降趋势 / 趋势回撤段 / 趋势反弹段”。
> 系统角色：**cosplay 一条阻力带**——在带内提供流动性、吸收冲击，价格回到中枢后赚取差价；带被有效击穿时立刻放弃稳定器角色。

---

## 1. 策略定位

### 1.1 一句话

系统围绕一条**自适应阻力带**挂单：带下沿分批买、带上沿分批卖，用**正态分布的价位梯**避免所有单子挤在同一价格；用**有界伪马丁**承接回撤；用 EMA / MACD / KDJ / ATR / VOL 共同决定“现在该不该接、接多少、什么时候认错”。

### 1.2 赚的是什么钱

- 主收益：**带内均值回归的差价**。买在带下沿附近，卖回中枢或带上沿。
- 次收益：带被有效突破后的**顺势延续**（只做一次金字塔加仓，不做马丁）。
- 不是无风险做市：带边成交天然伴随逆向选择，所以必须有拒绝确认、失效价、锁仓/止损和仓位上限。

### 1.3 系统扮演的三个角色

| 角色 | 触发 | 行为 |
|---|---|---|
| 稳定器 | 价格在带内、波动正常、趋势不强 | 双侧挂单，带下沿买、带上沿卖，正态分布价位梯 |
| 追随者 | 带被有效突破、量能放大、EMA/MACD 同向 | 只做突破方向，回踩加仓，金字塔递减，不锁仓、不马丁 |
| 退出者 | 带失效、波动失控、回撤超限 | 撤单、止损或锁仓，停止加仓，进入冷却 |

---

## 2. 指标职责与计算口径

所有指标只使用**已收盘 K 线**；结构层用 15m，执行层用 1m，必要时用 5m 确认。数据不足直接 fail closed。

### 2.1 EMA（趋势与公允价）

```text
α = 2 / (N + 1)
EMA_t = α × close_t + (1 − α) × EMA_{t−1}
```

| 周期 | 用途 |
|---|---|
| EMA20（15m） | 短期趋势、回踩锚点、带中枢成分 |
| EMA60（15m） | 中期趋势、方向过滤 |
| EMA9 / EMA21（1m） | 执行层回踩与动能确认 |

用法：

- `EMA20 > EMA60` 且两者斜率向上 → 只允许“回调买”，禁止重仓逆势空。
- `EMA20 < EMA60` 且斜率向下 → 只允许“反弹卖”，禁止重仓逆势多。
- 两线走平、价格围绕其震荡 → 进入双侧阻力带模式。
- 斜率归一化：`slope_ema = (EMA_t − EMA_{t−k}) / (k × ATR)`，用于趋势强度与突破切轨判断。

### 2.2 MACD（动量与背离）

```text
DIF = EMA12(close) − EMA26(close)
DEA = EMA9(DIF)
HIST = DIF − DEA
```

| 信号 | 多头含义 | 空头含义 |
|---|---|---|
| HIST > 0 且递增 | 动量向上，允许回调买 | — |
| HIST < 0 且递减 | — | 动量向下，允许反弹卖 |
| DIF 上穿 DEA | 金叉，回调结束的确认 | — |
| DIF 下穿 DEA | — | 死叉，反弹结束的确认 |
| 价格新高 / HIST 新低 | 顶背离，禁止追多 | — |
| 价格新低 / HIST 新高 | — | 底背离，禁止追空 |

MACD 在本策略中**不单独开仓**，只做“动量确认”和“否决”：逆势侧仓位遇到强反向 HIST 时，不允许加仓，优先减仓/锁仓。

### 2.3 KDJ（摆动与入场时机）

> 你提到的 `jdk` 按 **KDJ** 指标处理（随机指标）。

```text
RSV = (close − LLV(low, 9)) / (HHV(high, 9) − LLV(low, 9)) × 100
K = 2/3 × K_prev + 1/3 × RSV
D = 2/3 × D_prev + 1/3 × K
J = 3K − 2D
```

| 区域 | 多头 | 空头 |
|---|---|---|
| `J < 20` | 超卖，带下沿买的加分项 | 禁止追空 |
| `J > 80` | 禁止追多 | 超买，带上沿卖的加分项 |
| `K 上穿 D` 且 `J < 50` | 金叉，回调买确认 | — |
| `K 下穿 D` 且 `J > 50` | — | 死叉，反弹卖确认 |
| `J > 100` / `J < 0` | 极端，减仓/不追 | 极端，减仓/不追 |

KDJ 只用于**时机**，不用于方向。方向由 EMA + MACD 决定。

### 2.4 ATR（波动、带宽、止损、仓位）

```text
TR_t = max(high − low, |high − close_{t−1}|, |low − close_{t−1}|)
ATR14 = Wilder_EMA(TR, 14)
ATR_pct = ATR14 / close × 100
ATR_rank = percentile_rank(ATR_pct, 最近 100 根)
```

用途：

- 带宽：`W` 至少覆盖 `k_atr × ATR`。
- 止损：失效距离用 ATR 缓冲，避免被单根插针扫掉。
- 仓位：波动越大，单笔名义越小（波动率目标）。
- 风控：`ATR_rank > 90` 视为大波动，禁止新增加仓，只允许减仓/锁仓。

### 2.5 VOL（量能、VWAP、OBV）

```text
vol_ratio = volume / MA(volume, 20)
VWAP_N = Σ(typical_i × volume_i) / Σ volume_i
typical_i = (high_i + low_i + close_i) / 3
OBV_t = OBV_{t−1} + sign(close_t − close_{t−1}) × volume_t
```

| 场景 | 含义 | 动作 |
|---|---|---|
| 带边缩量（`vol_ratio < 0.7`） | 抛压/买压衰竭 | 允许带边入场 |
| 带边放量下跌（`vol_ratio > 1.5` 且收阴） | 真突破/恐慌 | 禁止接多，撤多单 |
| 突破放量（`vol_ratio > 1.5`） | 突破有效 | 允许顺势追单 |
| 突破缩量 | 假突破 | 不追，等回踩 |
| OBV 与价格背离 | 趋势动能减弱 | 减仓/不追 |

### 2.6 多周期分工

| 周期 | 职责 |
|---|---|
| 15m | 趋势方向、阻力带中枢/带宽、ATR 区间、MACD/KDJ 结构 |
| 5m | 回踩/反弹确认、量能确认 |
| 1m | 带边触碰、拒绝确认、正态价位梯的触发与撤挂 |

---

## 3. 阻力带怎么算

### 3.1 中枢 `C`

中枢取 EMA 快慢均线中值，上轨与下轨围绕它对称展开：

```text
EMA_mid = (EMA20 + EMA60) / 2
C       = EMA_mid
```

- 上轨 `B_hi = C + W` 作为空头阻力，下轨 `B_lo = C − W` 作为多头支撑。
- 趋势过滤交给结构有效性（§3.4）与突破切轨状态机，不再用 VWAP 混合或带偏斜来改变中枢。

### 3.2 半宽 `W`

```text
σ_close = std(close, N)
W_raw   = max(k_atr × ATR14, k_sigma × σ_close)
W       = clamp(W_raw,
                band_min_bps × C / 20000,
                band_max_bps × C / 20000)
```

建议初值：`k_atr = 1.2`、`k_sigma = 1.0`、`band_min_bps = 30`、`band_max_bps = 250`（`band_min/max_bps` 按**全宽**计，因此半宽除以 20000）。

- 带宽必须覆盖双边手续费 + 滑点，否则不交易（见 §6.4）。
- `W` 每次 15m 收盘重算；1m 执行期间锁定最近一次值，避免带宽抖动导致频繁撤挂。

### 3.3 上下轨（对称）

上下轨严格围绕 EMA 中值对称，不再按斜率偏斜：

```text
B_hi = C + W      // 上轨：空头阻力
B_lo = C − W      // 下轨：多头支撑
```

- 趋势强弱只用于有效性判断与突破切轨，不改变带宽对称性。
- 斜率与 MACD 仍参与趋势强度/动量评分，但不再制造非对称带。

### 3.4 带有效性

不是画一条带就能做。必须同时满足：

```text
1) 包含率：最近 N 根 15m 中，close 落在 [B_lo, B_hi] 的比例 ≥ band_containment_min（默认 0.70）
2) 触碰次数：最近 N 根中，下沿/上沿各至少触碰 touch_min 次（默认 2 次）
3) 带宽合理：band_min_bps ≤ 2W/C×10000 ≤ band_max_bps（按全宽）
4) 趋势不过强：trend_strength ≤ trend_max（默认 1.5）
5) 极值轨一致：`d_lo ∈ [ext_min_dist_w, ext_max_dist_w]` 或 `d_hi` 镜像成立（见 §3.5）
6) 数据完整：ATR、σ、VWAP、极值轨均有效；否则不下单
```

`trend_strength`：

```text
trend_strength = |EMA20 − EMA60| / ATR14 + |DIF| / ATR14
```

- `trend_strength > trend_max`：带内均值回归失效，切趋势模式（只顺势、不逆势、不做马丁）。
- `trend_strength` 适中且包含率达标：正常双侧阻力带。
- 两者都不满足：空仓等待。

### 3.5 极值轨（真正的挂单锚点）

阻力带回答“能不能做”，**极值轨回答“具体挂在哪”**。你习惯挂极值附近，所以默认 `anchor_mode = "extreme"`：价格梯围绕最近的有效极值展开，而不是围绕统计带边。

#### 3.5.1 极值轨定义

```text
N_ext = extreme_lookback_bars（默认 60 根 15m，约 15 小时）
q_ext = extreme_quantile（默认 0.05）

E_lo_raw = quantile(low,  q_ext, N_ext)
E_hi_raw = quantile(high, 1 − q_ext, N_ext)

E_lo = E_lo_raw − ext_buffer_atr × ATR      // 买单锚点：略低于极值
E_hi = E_hi_raw + ext_buffer_atr × ATR      // 卖单锚点：略高于极值
```

- 用**分位极值**而不是单一最低/最高，避免一根插针把整条轨拉歪。
- 更稳健的实现：只接受“已确认摆动极值”——某根 low 是前后各 `extreme_confirm_bars` 根内的最低点；没有确认极值就不挂单。
- 极值轨每根 15m 收盘更新；1m 执行期间锁定，避免每根 1m 都追着新低/新高移动。

#### 3.5.2 极值轨与阻力带的一致性

极值不能离中枢太近，也不能远到带已经失效：

```text
d_lo = (C − E_lo) / W
d_hi = (E_hi − C) / W
要求：ext_min_dist_w ≤ d_lo ≤ ext_max_dist_w（默认 0.55 ~ 1.45）
      卖单镜像
```

| 情况 | 含义 | 动作 |
|---|---|---|
| `d_lo < ext_min_dist_w` | 极值离中枢太近，不是真正的带边 | 不挂买单，等待 |
| `d_lo > ext_max_dist_w` | 极值已经跑到带外，带可能失效 | 不挂买单，撤单/转趋势模式 |
| 极值在区间内 | 结构极值与统计带一致 | 允许围绕极值挂单 |

#### 3.5.3 极值轨被击穿

极值轨会移动，但不能“追着新低挂”：

```text
新低伴随 vol_ratio > breakout_vol_mult 且 EMA/MACD 同向向下
→ 极值轨失效，撤销所有买单
→ 不把锚点下移去接飞刀
→ 等待新的已确认摆动极值，且带重新有效
```

- 缩量新低：可以视为假突破，保留原极值轨，但只允许一次、且必须在带内。
- 放量新低：直接失效，不再挂多。
- 卖单镜像。

#### 3.5.4 锚点模式

| 模式 | 首仓锚点 | 加仓锚点 | 适用 |
|---|---|---|---|
| `extreme`（默认） | `E_lo` / `E_hi` | `E_lo − (k−1)×rung_gap_atr×ATR`（买） | 你现在的挂单习惯：贴极值 |
| `band` | `C ∓ entry_center_z×W` | `C ∓ rung_center_z[k]×W` | 极值不可用时的统计带兜底 |

> 默认只用 `extreme`；极值轨无效就不挂单，不偷偷退回 `band` 模式。

---

## 4. 入场位置：六维评分

入场不是“价格碰到某条线”就下单，而是六个维度同时打分。任一硬否决触发，直接不下单。

### 4.1 六个维度

| 维度 | 指标 | 买方向打分 | 卖方向打分 |
|---|---|---|---|
| 趋势 `S_trend` | EMA20/60、斜率 | 多头排列 + 斜率向上 = 高 | 空头排列 + 斜率向下 = 高 |
| 动量 `S_mom` | MACD HIST、DIF/DEA | HIST > 0 且递增 = 高 | HIST < 0 且递减 = 高 |
| 摆动 `S_osc` | KDJ | `J` 越低、K 上穿 D = 高 | `J` 越高、K 下穿 D = 高 |
| 量能 `S_vol` | vol_ratio、OBV | 带边缩量、OBV 不创新低 = 高 | 带边缩量、OBV 不创新高 = 高 |
| 波动 `S_regime` | ATR_rank、带宽 | 20~80 分位 = 高；>90 = 0 | 同左 |
| 位置 `S_pos` | `z = (mark − C) / W` | 越靠下沿 = 高 | 越靠上沿 = 高 |

### 4.2 计算方法

买方向：

```text
hist_slope_norm = clamp((HIST_t − HIST_{t−3}) / (0.1 × ATR), −1, 1)

S_trend = clamp( (EMA20 − EMA60) / (0.5 × ATR) + slope_ema, 0, 1 )
S_mom   = clamp( (HIST / (0.3 × ATR)) + hist_slope_norm, 0, 1 )
S_osc   = clamp( (30 − J) / 30 + 0.2 × (K > D ? 1 : 0), 0, 1 )
S_vol   = clamp( (0.8 − vol_ratio) / 0.5, 0, 1 ) × (OBV 不创新低 ? 1 : 0.5)
S_regime= 1 − clamp(|ATR_rank − 50| / 50, 0, 1)
S_pos   = clamp( (entry_zone_hi − |z|) / (entry_zone_hi − entry_zone_lo), 0, 1 )

L_buy = 0.25×S_trend + 0.20×S_mom + 0.15×S_osc
      + 0.15×S_vol + 0.10×S_regime + 0.15×S_pos
```

卖方向镜像（`J` 改为 `(J − 70)/30`，`HIST` 取反，位置取上沿）。

`L >= min_entry_score`（默认 0.62）才进入价位梯挂单。

### 4.3 硬否决（任一触发即禁止）

```text
1) EMA 强反向：做多时 EMA20 < EMA60 且 slope_ema < −0.5；
   做空时 EMA20 > EMA60 且 slope_ema > +0.5
2) MACD 强反向：做多时 HIST < 0 且 |HIST| > 0.5×ATR；
   做空时 HIST > 0 且 |HIST| > 0.5×ATR
3) ATR_rank > 95：大波动，不新开仓
4) |z| > fail_z 或极值轨被放量击穿：带已失效，不接飞刀
5) 带宽收益不足：见 §6.4
6) 数据缺失 / 指标无效 / 极值轨未确认
7) 当日回撤或组合保证金已触发熔断
```

### 4.4 趋势模式下的入场

当 `trend_strength > trend_max`：

- 不再做带内逆势单。
- 只允许**顺趋势回踩**入场：价格回到 EMA20 或带上沿（上升趋势）/ 下沿（下降趋势）附近。
- 入场评分去掉 `S_osc` 的超买超卖项，权重转移到 `S_trend + S_mom + S_vol`。
- 不加马丁，只允许金字塔加仓（见 §10）。

---

## 5. 委托价格：正态分布价位梯

### 5.1 为什么不用单一价格

如果所有首仓都挂在 `B_lo`：

- 价格差 1 tick 没碰到 → 完全错过；
- 价格快速穿过 → 全部在同一瞬间成交，平均成本没有改善；
- 价格在带边反复摩擦 → 同一价格反复撤挂，增加撤单率和手续费风险。

**正态分布价位梯**把同一档预算拆到若干价位：中间密、两侧疏，既能接住“差一点”的回踩，也能在继续下探时拿到更优价格。

### 5.2 数学定义

对某一档（首仓或第 k 档），给定：

```text
zone_lo, zone_hi  = 该档允许挂单的价格区间
μ                 = 该档的价格中心
σ                 = 该档的价格离散度（由带宽 W 决定）
n_levels          = 该档拆分的价位数量
```

先求价格区间在正态分布中的分位范围：

```text
p_lo = Φ((zone_lo − μ) / σ)
p_hi = Φ((zone_hi − μ) / σ)
```

再在 `[p_lo, p_hi]` 上等分取点：

```text
p_i = p_lo + (i + 0.5) / n_levels × (p_hi − p_lo)   , i = 0..n_levels−1
P_i = μ + σ × Φ⁻¹(p_i)
```

- `Φ` 是标准正态 CDF，`Φ⁻¹` 是其反函数。
- `P_i` 就是第 i 个挂单价；因为分位等分，价格在 μ 附近更密、在区间两端更疏。
- 买单按价格从高到低排序（先接浅回踩），卖单从低到高排序。
- 所有 `P_i` 必须对齐 tick，并满足“买单 ≤ mark − 1 tick / 卖单 ≥ mark + 1 tick”；不满足的价位丢弃，不追价。

### 5.3 每档的价格中心与离散度

以买单为例，先按 `anchor_mode` 选锚点。

**extreme 模式（默认）**：

```text
首仓档：
  μ_1   = E_lo                            // 极值轨锚点（已含 ext_buffer_atr）
  σ_1   = entry_sigma_frac × W            // 默认 0.18
  zone  = [μ_1 − entry_ext_depth_atr × ATR,   // 默认 0.35
           μ_1 + entry_ext_inside_atr × ATR]  // 默认 0.15

第 k 加仓档：
  μ_k   = E_lo − (k−1) × rung_gap_atr × ATR   // 默认 rung_gap_atr = 0.45
  σ_k   = rung_sigma_frac × W                 // 默认 0.12
  zone_k= [μ_k − rung_zone_half_atr × ATR,    // 默认 0.18
           μ_k + rung_zone_half_atr × ATR]
  要求：zone_k 的最低买价 > 失效价，且与上一档 zone 不重叠
```

**band 模式（兜底/回测对照）**：

```text
首仓档：
  μ_1   = C − entry_center_z × W          // 默认 entry_center_z = 1.0
  σ_1   = entry_sigma_frac × W            // 默认 0.18
  zone  = [C − entry_zone_hi × W, C − entry_zone_lo × W]
        // 默认 entry_zone_lo = 0.80, entry_zone_hi = 1.15

第 k 加仓档：
  μ_k   = C − rung_center_z[k] × W        // 默认 [1.35, 1.60, 1.85]
  σ_k   = rung_sigma_frac × W             // 默认 0.12
  zone_k= [C − (rung_center_z[k] + rung_zone_half) × W,
           C − (rung_center_z[k] − rung_zone_half) × W]
        // 默认 rung_zone_half = 0.12
```

卖单镜像：`extreme` 模式把 `E_lo` 换成 `E_hi`、减号换加号；`band` 模式用 `C + …`。所有 zone 最终都要与 `fail_z` 失效价、最小价差和 tick 对齐做一次夹取。

### 5.4 每档内部的资金分配

每一档有独立预算 `budget_k`（见 §6.2）。在该档内部，按正态密度分配：

```text
w_i = φ((P_i − μ) / σ)
w_i = w_i / Σ w_j
size_i = budget_k × w_i / P_i        // 名义 → 币量/张数
```

- 中心价位权重最高，两端权重低；这同时满足“价位正态分布”和“中心仓位更重”。
- 每个 `size_i` 都要过最小张数；小于最小张数的价位合并到相邻价位，不放大单笔。
- 单档总名义不得超过 `max_level_notional_usdt`。

### 5.5 首仓示例（极值轨模式）

假设：

```text
C = 100.00, W = 2.00, ATR = 0.80
E_lo_raw = 97.62
ext_buffer_atr = 0.05 → E_lo = 97.58
entry_sigma_frac = 0.18 → σ = 0.36
zone = [E_lo − 0.35×ATR, E_lo + 0.15×ATR] = [97.30, 97.70]
n_levels = 5
```

计算得到 5 个价位（示意）：

| i | 分位 p_i | 价格 P_i | 权重 w_i | 含义 |
|---|---|---|---|---|
| 0 | 0.259 | 97.35 | 0.17 | 最深，少量 |
| 1 | 0.342 | 97.43 | 0.20 | 较深 |
| 2 | 0.424 | 97.51 | 0.21 | 极值下方，最重 |
| 3 | 0.506 | 97.59 | 0.21 | 极值附近 |
| 4 | 0.588 | 97.66 | 0.21 | 极值上方，少量 |

效果：大部分仓位集中在 `E_lo` 附近，少量向极值下方延伸接插针；价格只回踩到极值上方也能成交一部分，不会因为差 1 tick 全部错过。

### 5.6 加仓档的正态梯

每个加仓档同样用 §5.2 的公式，只是 `μ_k / σ_k / zone_k` 不同。

- **extreme 模式（默认）**：第 1 加仓档中心 `E_lo − 0.45×ATR`，第 2 档 `E_lo − 0.90×ATR`，第 3 档 `E_lo − 1.35×ATR`；每档 zone 半宽 `rung_zone_half_atr×ATR`。
- **band 模式**：第 1 加仓档中心 1.35W，第 2 档 1.60W，第 3 档 1.85W。
- 每档 `n_levels` 建议 3~5。
- 最后一档的 `zone` 必须仍在失效价之内（买单价 > 失效价，卖单价 < 失效价），且 `|z| < fail_z`（默认 2.10）。
- 相邻档的 zone 不重叠；若重叠，后一档自动内缩到前一档之外。

### 5.7 撤挂与重启

- 每个价位带唯一 reason：`band_entry_1_3`（第 1 档第 3 个价位）、`band_rung_2_1`。
- 15m 中枢/带宽/极值轨变化超过 `band_refresh_move_bps`（默认 5bp）时，撤掉未成交价位并按新锚点重挂；已成交档位不撤。
- 极值轨单次移动超过 `ext_refresh_atr × ATR`（默认 0.5）时，视为结构变化，必须先撤单再重挂，禁止边撤边追。
- 重启后根据挂单 reason 与成交记录重建“已成交到第几档”；重建失败 → 只管理已有仓位，不再加仓（fail closed）。
- 同一价位不重复挂单；已存在同 reason 挂单则跳过。

---

## 6. 伪马丁加仓

### 6.1 档数与预算口径

按你的口径：**档数绝对配置，每档总投入为 `n` 倍预算，线性不倍增**。

```text
rung_count            = 总档数（含首仓），默认 4（首仓 + 3 个加仓档）
rung_budget_multiple n = 每档相对基准预算的倍数，默认 1.0
rung_base_margin B     = 基准预算（USDT），默认 5.0

第 k 档累计保证金 = k × n × B
第 k 档新增保证金 = n × B
总占用上限       = rung_count × n × B
```

| `rung_count` | `n` | `B` | 累计（第 1/2/3/4 档） | 总占用 |
|---|---|---|---|---|
| 4 | 1.0 | 5 | 5 / 10 / 15 / 20 | 20 USDT |
| 4 | 1.5 | 5 | 7.5 / 15 / 22.5 / 30 | 30 USDT |
| 3 | 1.0 | 5 | 5 / 10 / 15 | 15 USDT |

- 每档预算再按 §5.4 拆到正态价位梯。
- 总占用同时受 `max_total_margin_usdt`、`max_gross_margin_usdt`、全局 80% 可用权益约束。
- 超限时**拒绝该档并记录原因**，不悄悄缩小档位。

### 6.2 加仓条件（必须全部满足）

```text
1) 阻力带仍有效（§3.4），且 |z| 未超过 fail_z
2) 极值轨未被放量击穿，且仍满足 `d_lo / d_hi` 一致性（§3.5）
3) 价格进入第 k 档 zone，且该档至少一个价位成交
4) 上一档已成交
5) ATR_rank ≤ 90，且带宽未扩张超过 band_expand_stop × 锁定 W
6) EMA/MACD 未出现强反向否决（§4.3 第 1、2 条）
7) 档间冷却 ≥ rung_cooldown_bars 根 1m
8) 总保证金未超限
9) 只有“主方向”允许加仓；逆势侧永不加仓
```

### 6.3 停止加仓并认错

任一触发，立即撤掉所有未成交加仓单：

```text
1) close 跌破失效价：
   买单失效价 = min(C − fail_z×W, 最近 swing_low − 0.25×ATR)
   卖单镜像
2) 连续 fail_bars 根 1m 收盘在带外
3) ATR_rank > 95 或 1m 振幅 > 2.5×ATR
4) 带宽扩张 > band_expand_stop × 锁定 W
5) 持仓时间 > max_hold_bars 且未达到首目标
6) 组合回撤 / 日亏损熔断
```

认错处理：

- 先撤单，再按 §8 决定“止损 / 锁仓 / 减仓”；
- 进入 `post_stop_cooldown_s` 冷却，本周期不再开新仓。

---

## 7. Buy / Sell 行为控制

阻力带内允许双向，但**方向和权限不对称**。

### 7.1 权限矩阵

| 市场状态 | 主方向（顺 EMA/MACD） | 逆势侧 | 加仓 | 锁仓 |
|---|---|---|---|---|
| 上升趋势 + 带有效 | 带下沿 Buy，`1.0×` | 带上沿 Sell，`0.3×` | 仅 Buy 可加 | 仅主仓可锁 |
| 下降趋势 + 带有效 | 带上沿 Sell，`1.0×` | 带下沿 Buy，`0.3×` | 仅 Sell 可加 | 仅主仓可锁 |
| 震荡带 | 下沿 Buy / 上沿 Sell 对称 | 对称 | 两侧都可加，但总档数共享 | 主仓可锁 |
| 趋势过强 | 只做顺趋势回踩 | 禁止 | 不做马丁，只做金字塔 | 不锁，直接止损 |
| 带失效 | 禁止 | 禁止 | 禁止 | 禁止锁仓，立即退出 |

### 7.2 逆势侧的硬限制

- 只用 `0.3 × n × B`；
- 只做一次，不加仓、不锁仓、不扛单；
- 止盈：回到中枢 `C` 即平 100%；
- 止损：`secondary_stop_roe` 或带失效价，先到先执行；
- 最长持仓 `secondary_max_hold_bars`，超时市价平；
- 主方向突破时，逆势侧立即市价平，不等回中枢。

### 7.3 双边同时成交

允许发生，但必须限制总占用：

```text
gross_margin = 多仓保证金 + 空仓保证金
gross_margin ≤ max_gross_margin_usdt
```

处理顺序：

1. 先平逆势侧（亏损侧），不摊平；
2. 主方向保留，按 §9 止盈/锁仓/止损；
3. 若逆势侧亏损达到 `secondary_stop_roe`，直接市价平。

---

## 8. 风险管控

### 8.1 单笔风险

```text
risk_usdt = equity × risk_per_trade_pct / 100
stop_dist = fail_z × W + 0.25 × ATR      // 或 swing 结构止损
size_total = risk_usdt / stop_dist
```

- `size_total` 是**满档总仓位**，不是首仓。
- 首仓、加仓、逆势侧都从总风险预算里扣。
- 波动率目标缩放：

```text
vol_scale = clamp(target_atr_pct / ATR_pct, 0.5, 1.5)
size_total ×= vol_scale
```

### 8.2 组合约束

| 约束 | 默认 | 说明 |
|---|---|---|
| `max_symbol_margin_usdt` | 30 | 单币种保证金上限 |
| `max_gross_margin_usdt` | 45 | 多空合计上限 |
| `max_portfolio_risk_pct` | 3% | 所有币种同时打止损的最大权益损失 |
| `max_concurrent_symbols` | 4 | 同时持仓币种数 |
| `majors_group_risk_pct` | 2% | BTC/ETH/SOL 等高相关组的总风险上限 |
| `participation_cap_pct` | 1% | 单笔名义 ≤ 最近 1m 成交额 × 1% |

### 8.3 保证金与强平缓冲

```text
预计保证金率 = (可用权益 + 新增保证金) / 新增后总维持保证金
要求 ≥ maintenance_safety_factor（默认 2.0）
```

- 不满足则拒绝该档，不缩量。
- 100x 杠杆下该条件几乎无法满足；新策略建议 **5~10x 独立分组**，或至少把总保证金压到强平线之外。
- 每次加仓前重新计算，不用缓存值。

### 8.4 回撤与熔断

```text
1) 日内亏损 ≥ daily_loss_limit_pct → 停止新开仓，只允许减仓
2) 权益从峰值回撤 ≥ drawdown_soft_pct → 所有新仓规模 ×0.5
3) 权益从峰值回撤 ≥ drawdown_hard_pct → 停止交易，人工复核
4) 连续 N 次止损 → 冷却 M 分钟
5) 交易所错误 / 数据断流 / 价差异常 → 撤单并暂停
```

### 8.5 数据与执行风控

- 行情断流、K 线缺口、ATR 无效 → fail closed，不下单。
- 买卖价差 > `max_spread_bps` → 不挂被动单。
- 下单后未成交超过 `order_ttl_s` → 撤单重挂，不追价。
- 单批撤挂次数超过 `order_churn_limit` → 暂停该币种。

---

## 9. 解套与锁仓

> 详细状态机、软减仓、成本门槛与回测要求见 [lock_hedge_unwind.md](lock_hedge_unwind.md)。

锁仓不是“抗单”，而是**在带仍有效、但回撤过深时，用反向仓位临时冻结 delta**。带一旦失效，禁止锁仓，直接止损。

### 9.1 何时允许锁仓

必须同时满足：

```text
1) 主仓 ROE ≤ −lock_trigger_roe（默认 −12%）
2) 带仍有效：|z| < fail_z，且 §3.4 成立
3) 逆向动量强：MACD HIST 反向且 |HIST| > 0.5×ATR，或 EMA 斜率逆向
4) ATR_rank ≥ 60（波动足够大，硬止损容易被插针）
5) 尚未锁过仓（每轮只锁一次）
6) 锁仓后 gross_margin ≤ max_gross_margin_usdt
7) 预期回归收益 > 锁仓成本（见 §9.4）
```

### 9.2 锁仓规模与方式

```text
hedge_ratio = 0.6            // 默认锁 60% 主仓
hedge_size  = primary_size × hedge_ratio
hedge_size  = min(hedge_size, max_hedge_size)
```

- 用**限价单**在带上沿（多仓被套时开空）/ 下沿（空仓被套时开多）挂；急跌/急涨可用市价，但必须有 `slippage_cap_bps`。
- 锁仓单不是 reduce_only（它是新开反向仓）。
- 锁仓后状态置 `LOCKED`：撤销所有加仓单，禁止再马丁。
- 锁仓本身不加杠杆预算，必须从 `max_gross_margin` 里扣。

### 9.3 解锁规则

按优先级执行：

| 条件 | 动作 |
|---|---|
| 价格回到 `C ± 0.25W`，MACD HIST 收缩，KDJ 金叉/死叉 | 先平 50% 对冲仓，观察 `unlock_confirm_bars` 根 1m；再平剩余 |
| 主仓回到成本价附近 | 同时平主仓与对冲仓，锁定小亏/保本 |
| 趋势反向确认（EMA20 与 EMA60 反向交叉，MACD HIST 扩张） | **认错**：先平主仓，再平对冲仓，不反向加仓 |
| 锁仓时间 > `lock_max_bars` | 两仓各减 50%，下一周期仍未解决则全平 |
| 带失效 | 立即全平，不再解锁等待 |

### 9.4 锁仓成本门槛

```text
锁仓成本_bps = 双边手续费 + 预计滑点 + 资金费占用
预期回归收益_bps = (|mark − C| / mark) × 10000
要求：预期回归收益_bps ≥ 锁仓成本_bps × lock_cost_multiple（默认 2.0）
```

不满足时，锁仓没有意义，直接按止损处理。

### 9.5 禁止事项

- 带失效后禁止锁仓；
- 逆势侧仓位禁止锁仓，直接平；
- 不允许“锁了再加”；
- 不允许对锁仓仓再开对冲（禁止三层嵌套）；
- 锁仓后不允许提高杠杆或挪用其他币种保证金。

---

## 10. 大波动与逆势侧仓位处理

### 10.1 大波动识别

```text
vol_spike = ATR_rank > 90
        或 最近 1m 振幅 > 2.5×ATR
        或 vol_ratio > 2.0 且价格逆向运行
```

### 10.2 大波动动作

1. 撤销所有未成交的被动单（防止在跳空里被扫）；
2. 禁止新开仓、禁止加仓；
3. 带宽临时放大 `W × vol_widen_mult`（默认 1.3），等波动回落再恢复；
4. 主仓：按 §9 判断锁仓或止损；
5. 逆势侧：立即市价平，不锁、不扛；
6. 顺势侧：已有盈利仓可移动止损，不新增加仓；
7. 记录 `vol_spike` 原因码，供回测归因。

### 10.3 逆势侧回撤处理

逆势侧的定义就是“与 EMA/MACD 主方向相反的小仓”。它的存在只为赚一次回归，不承担趋势风险：

```text
1) 亏损达到 secondary_stop_roe → 市价平
2) 价格突破带边 + 0.25×ATR → 市价平
3) 持仓超过 secondary_max_hold_bars → 市价平
4) ATR_rank > 90 → 市价平
5) 主方向 MACD 金叉/死叉确认 → 市价平
```

### 10.4 主仓回撤处理顺序

```text
回撤未到 lock_trigger_roe：
  → 正常持有，按档位加仓（若结构有效）
回撤到 lock_trigger_roe 且带仍有效：
  → 锁仓（§9）
回撤到 lock_trigger_roe 但带已失效：
  → 直接止损，禁止锁仓
回撤到 hard_stop_roe：
  → 无条件市价平，不管带是否有效
```

---

## 11. 顺势仓加仓（金字塔，不是马丁）

### 11.1 触发

```text
上升趋势突破：
  close > B_hi + breakout_atr × ATR
  且 vol_ratio ≥ breakout_vol_mult（默认 1.5）
  且 EMA20 > EMA60，MACD HIST > 0 且递增

下降趋势突破镜像。
```

### 11.2 加仓方式

- 只在**回踩确认**时加，不在突破瞬间追；
- 回踩锚点：突破后的带上沿 / EMA20 / 前一根突破 K 线中点；
- 回踩价位同样用 §5 的正态分布价位梯，但 `n_levels` 更少（2~3）；
- 规模金字塔递减：

```text
第 1 次加仓 = 首仓 × 0.50
第 2 次加仓 = 首仓 × 0.25
最多 2 次，之后不再加
```

- 每次加仓后，止损上移到“最近一次加仓价 − 1.0×ATR”（多）或 `+1.0×ATR`（空），至少保本。
- 若 MACD 出现顶背离/底背离，或 KDJ 进入极端区，取消后续加仓并部分止盈。

### 11.3 与伪马丁的区别

| 维度 | 带内伪马丁 | 顺势金字塔 |
|---|---|---|
| 方向 | 逆短期波动、顺大趋势 | 顺突破方向 |
| 加仓价 | 越走越差（摊平） | 越走越好（确认） |
| 规模 | 线性增加（k×n×B） | 递减（1.0 / 0.5 / 0.25） |
| 止损 | 带失效价 | 前一次加仓价 ± ATR |
| 锁仓 | 允许主仓锁仓 | 不锁，直接止损/追踪 |

---

## 12. 状态机与时间轴

```text
IDLE
  │ 带有效性通过
  ▼
BAND_ARMED
  │ 六维评分通过 + 正态价位梯挂单
  ▼
ENTRY_LADDER
  │ 首档成交
  ▼
POSITION ──► TP（回中枢/对侧带）
  │  │
  │  ├──► RUNG_ADD（结构有效、档位触发）
  │  ├──► HEDGE_LOCKED（回撤深、带仍有效）
  │  ├──► TREND_ADD（突破回踩）
  │  └──► STOPPED（带失效/硬止损/大波动）
  ▼
COOLDOWN
```

- 每根 15m 收盘：重算 EMA/MACD/KDJ/ATR/VWAP、中枢 `C`、带宽 `W`、带有效性。
- 每根 5m 收盘：更新回踩/反弹确认与量能。
- 每根 1m 收盘：更新 `z`、KDJ、MACD HIST、触碰/拒绝确认、价位梯触发。
- 任何时刻：数据缺失、带宽不足、价差过大、保证金不足 → fail closed。

---

## 13. 参数表（建议初值）

默认值唯一来源：`src/bigbi/config/schema.py`；Rust 参数结构同步，不在运行时二次套默认。

### 13.1 指标

| 参数 | 默认 | 说明 |
|---|---|---|
| `ema_fast` | 20 | 15m 快线 |
| `ema_slow` | 60 | 15m 慢线 |
| `macd_fast/slow/signal` | 12/26/9 | MACD |
| `kdj_n/k/d` | 9/3/3 | KDJ |
| `atr_n` | 14 | ATR |
| `atr_rank_n` | 100 | ATR 分位窗口 |
| `vol_ma_n` | 20 | 量能均线 |
| `vwap_n` | 96 | VWAP 窗口（15m，约 1 天） |

### 13.2 阻力带

| 参数 | 默认 | 说明 |
|---|---|---|
| `k_atr` | 1.2 | 半宽 ATR 倍数 |
| `k_sigma` | 1.0 | 半宽收盘标准差倍数 |
| `band_min_bps` | 30 | 带宽下限（bp） |
| `band_max_bps` | 250 | 带宽上限（bp） |
| `band_containment_min` | 0.70 | 收盘包含率下限 |
| `touch_min` | 2 | 上下沿最少触碰次数 |
| `skew_norm` | 1.0 | 带偏斜归一化 |
| `trend_max` | 1.5 | 趋势强度上限 |
| `band_expand_stop` | 1.25 | 带宽扩张停止加仓倍数 |
| `band_refresh_move_bps` | 5 | 带移动超过该值重挂 |

### 13.3 入场与正态梯

| 参数 | 默认 | 说明 |
|---|---|---|
| `min_entry_score` | 0.62 | 六维综合分下限 |
| `anchor_mode` | `extreme` | 挂单锚点：极值轨 / 统计带兜底 |
| `extreme_lookback_bars` | 60 | 极值轨回看根数（15m） |
| `extreme_quantile` | 0.05 | 极值分位（过滤单根插针） |
| `extreme_confirm_bars` | 3 | 摆动极值确认根数（前后各 N 根） |
| `ext_buffer_atr` | 0.05 | 极值外侧缓冲（×ATR） |
| `ext_min_dist_w` | 0.55 | 极值距中枢的最小距离（×W） |
| `ext_max_dist_w` | 1.45 | 极值距中枢的最大距离（×W） |
| `ext_refresh_atr` | 0.50 | 极值轨移动超过该值必须重挂（×ATR） |
| `entry_ext_depth_atr` | 0.35 | 首仓向极值外侧延伸（×ATR） |
| `entry_ext_inside_atr` | 0.15 | 首仓向极值内侧延伸（×ATR） |
| `entry_sigma_frac` | 0.18 | 首仓价格离散度（×W） |
| `levels_per_rung` | 5 | 首仓价位数量 |
| `rung_gap_atr` | 0.45 | 极值模式下相邻加仓档间距（×ATR） |
| `rung_sigma_frac` | 0.12 | 加仓档离散度（×W） |
| `rung_zone_half_atr` | 0.18 | 极值模式下加仓档区间半宽（×ATR） |
| `rung_levels` | [4, 4, 3] | 各加仓档价位数量 |
| `fail_z` | 2.10 | 带失效位置（×W） |
| `fail_bars` | 2 | 连续带外确认根数 |
| `min_edge_bps` | 20 | 带宽扣除费率后的最小利润 |
| `entry_center_z` | 1.00 | **band 模式**首仓价格中心 |
| `entry_zone_lo/hi` | 0.80 / 1.15 | **band 模式**首仓允许区间 |
| `rung_center_z` | [1.35, 1.60, 1.85] | **band 模式**加仓档中心 |
| `rung_zone_half` | 0.12 | **band 模式**加仓档区间半宽（×W） |

### 13.4 伪马丁与仓位

| 参数 | 默认 | 说明 |
|---|---|---|
| `rung_count` | 4 | 总档数（含首仓） |
| `rung_budget_multiple` | 1.0 | 每档新增 = n×B |
| `rung_base_margin_usdt` | 5.0 | 基准预算 B |
| `rung_cooldown_bars` | 1 | 档间冷却（1m） |
| `max_symbol_margin_usdt` | 30 | 单币保证金上限 |
| `max_gross_margin_usdt` | 45 | 多空合计上限 |
| `max_level_notional_usdt` | 10 | 单价位名义上限 |
| `secondary_size_frac` | 0.30 | 逆势侧首仓系数 |
| `secondary_stop_roe` | 20.0 | 逆势侧止损（ROE%） |
| `secondary_max_hold_bars` | 30 | 逆势侧最长持仓（1m） |
| `risk_per_trade_pct` | 0.5 | 单次满档风险占权益 |
| `max_portfolio_risk_pct` | 3.0 | 组合总风险 |
| `participation_cap_pct` | 1.0 | 单笔占 1m 成交额上限 |

### 13.5 止损、锁仓与熔断

| 参数 | 默认 | 说明 |
|---|---|---|
| `stop_loss_roe` | 15.0 | 主仓硬止损（ROE%） |
| `max_hold_bars` | 60 | 主仓时间止损（1m） |
| `lock_trigger_roe` | 12.0 | 锁仓触发（ROE%） |
| `hedge_ratio` | 0.60 | 锁仓比例 |
| `max_hedge_size` | 与主仓同 | 锁仓上限 |
| `lock_cost_multiple` | 2.0 | 预期回归收益 / 锁仓成本 |
| `lock_max_bars` | 60 | 锁仓最长持仓（1m） |
| `unlock_confirm_bars` | 2 | 解锁确认根数 |
| `daily_loss_limit_pct` | 5.0 | 日亏损熔断 |
| `drawdown_soft_pct` | 10.0 | 软回撤 |
| `drawdown_hard_pct` | 20.0 | 硬回撤 |
| `max_spread_bps` | 8 | 最大买卖价差 |
| `order_ttl_s` | 30 | 挂单存活时间 |
| `post_stop_cooldown_s` | 900 | 止损后冷却 |

### 13.6 突破与顺势加仓

| 参数 | 默认 | 说明 |
|---|---|---|
| `breakout_atr` | 0.25 | 突破缓冲（×ATR） |
| `breakout_vol_mult` | 1.5 | 突破放量倍数 |
| `trend_add_1_frac` | 0.50 | 第一次顺势加仓（×首仓） |
| `trend_add_2_frac` | 0.25 | 第二次顺势加仓（×首仓） |
| `trend_add_max` | 2 | 最多顺势加仓次数 |
| `trend_stop_atr` | 1.0 | 顺势止损（×ATR） |

---

## 14. 工程落点

### 14.1 Rust（交易行为唯一归属）

新增 `bot-rust/src/resistance_band.rs`：

```rust
pub struct BandParams { /* 与 schema.py 字段一一对应 */ }

pub struct IndicatorSnapshot {
    pub ema_fast: f64,
    pub ema_slow: f64,
    pub macd_hist: f64,
    pub macd_hist_slope: f64,
    pub kdj_j: f64,
    pub kdj_cross: i8,          // +1 金叉 / -1 死叉 / 0 无
    pub atr: f64,
    pub atr_rank: f64,
    pub vol_ratio: f64,
    pub vwap: f64,
}

pub struct ExtremeRail {
    pub lo: f64,       // 买单锚点 E_lo（已含 ext_buffer_atr）
    pub hi: f64,       // 卖单锚点 E_hi
    pub valid: bool,
}

pub struct Band {
    pub center: f64,
    pub width: f64,
    pub lo: f64,
    pub hi: f64,
    pub valid: bool,
    pub trend_strength: f64,
    pub extreme: ExtremeRail,
}

pub struct PriceLevel {
    pub price: f64,
    pub size: f64,
    pub reason: String,
}

pub fn compute_indicators(candles_15m: &[Candle], candles_1m: &[Candle]) -> Option<IndicatorSnapshot>;
pub fn build_extreme_rail(candles_15m: &[Candle], ind: &IndicatorSnapshot, p: &BandParams) -> Option<ExtremeRail>;
pub fn build_band(ind: &IndicatorSnapshot, candles_15m: &[Candle], p: &BandParams) -> Option<Band>;
pub fn normal_ladder(center: f64, sigma: f64, lo: f64, hi: f64, n: usize, budget: f64, side: Side) -> Vec<PriceLevel>;
pub fn score_entry(ind: &IndicatorSnapshot, band: &Band, mark: f64, side: Side, p: &BandParams) -> Option<f64>;
pub fn calc_for_symbol(snapshot: &StateSnapshot, sym: &SymbolStrategy, out: &mut Vec<OrderIntent>);
```

要求：

- 纯函数、无 I/O、无隐藏状态；实盘与回测共用同一 `calc_for_symbol`。
- `Φ⁻¹` 用 Acklam 近似或固定分位表实现，必须单测覆盖 `Φ(Φ⁻¹(p)) ≈ p`。
- 所有价格按 tick 对齐；所有数量按 lot/min size 取整；不足最小张数合并，不放大。
- 原因码：`band_no_data` / `band_invalid` / `band_extreme_invalid` / `band_no_score` / `band_entry_ladder` / `band_rung_k_l` / `band_rung_wait` / `band_rung_cap` / `band_hedge_lock` / `band_hedge_unlock` / `band_vol_spike` / `band_invalidated` / `band_min_size`。

### 14.2 类型与分发

- `types.rs`：当前 `SymbolStrategy` 只有 `symbol / group / leverage`；接入时新增 `strategies: StrategiesParams`，其中包含 `resistance_band: BandParams`（这是新字段，不是恢复旧 ACZ 字段）。
- `orchestrator.rs`：`calc` 最前面分发：

```rust
if sym.strategies.resistance_band.enabled {
    crate::resistance_band::calc_for_symbol(snapshot, sym, &mut intents);
    continue;
}
```

- 同一币种只跑一个策略；新策略未启用时保持空意图。

### 14.3 Python（编排与 I/O）

- `schema.py` 新增 `ResistanceBandConfig`，挂到 `StrategiesConfig.resistance_band`，默认 `enabled=False`。
- 预算采用绝对值 `rung_base_margin_usdt`，不再引入百分比预算，避免两套口径。
- 配置示例：

```json
"resistance_band": {
  "enabled": false,
  "anchor_mode": "extreme",
  "extreme_lookback_bars": 60,
  "extreme_quantile": 0.05,
  "ema_fast": 20,
  "ema_slow": 60,
  "k_atr": 1.2,
  "levels_per_rung": 5,
  "rung_count": 4,
  "rung_budget_multiple": 1.0,
  "rung_base_margin_usdt": 5.0,
  "lock_trigger_roe": 12.0,
  "hedge_ratio": 0.6
}
```

### 14.4 回测

- `backtest.rs` 调用同一个 `calc_for_symbol`。
- 撮合保守：限价单只在价格穿越时成交；同根 K 线先到哪个价无法判断时按不利方向处理；手续费/滑点用配置。
- 锁仓必须模拟双边保证金、双边手续费和资金费；不能只按净仓计算。
- 正态价位梯要按每个价位独立撮合，不能合并成一个均价。

### 14.5 测试

1. `Φ⁻¹` 数值正确性；
2. 正态价位梯：价位递增、落在 zone 内、中心密两端疏、权重和为 1；
3. 带宽夹取与偏斜；
4. 极值轨：分位/确认摆动极值、`d_lo/d_hi` 一致性、放量击穿失效、极值轨移动后的重挂；
5. 六维评分边界与硬否决；
6. 加仓档不重叠、最后一档在失效价之内；
7. 锁仓触发/解锁/时间止损；
8. 大波动时撤单与禁止加仓；
9. 数据缺失返回 `None`；
10. 重启后按 reason 重建档位；重建失败不再加仓。

---

## 15. 回测与验证计划

### 15.1 对照组

| 组 | 目的 |
|---|---|
| A：纯阻力带，单价格挂单 | 验证“单价格”是否真的错过入场 |
| B：纯阻力带，正态价位梯（统计带锚点） | 验证正态梯是否改善成交率与均价 |
| C：B + 伪马丁 | 验证线性加仓是否提升净收益/回撤 |
| D：C + 锁仓 | 验证锁仓是否降低极端回撤 |
| E：C 无锁仓 | 对照锁仓成本与收益 |
| F：关闭逆势侧 | 验证双向是否必要 |
| G：极值轨锚点 + 正态梯 | 验证“贴极值挂单”相对统计带锚点的成交率/均价/回撤 |

### 15.2 指标

- 净收益、最大回撤、强平次数、胜率、平均单笔、平均持仓；
- 成交率、平均成交档位、平均成交价 vs 带中枢；
- 单价格组 vs 正态梯组的“错过率”和“滑点”；
- 锁仓次数、锁仓成本、解锁成功率、锁仓后最终盈亏；
- 大波动期间的回撤与恢复时间；
- 逆势侧 / 主方向 / 顺势加仓分别的盈亏。

### 15.3 通过标准

1. 无强平；
2. 最大回撤低于 ACZ 历史基线；
3. 扣除手续费、滑点、资金费后净收益为正；
4. 正态梯组（B）成交率高于单价格组（A），且均价不劣于 A；
5. 锁仓组（D）最大回撤显著低于无锁仓组（E），且净收益不被锁仓成本吃掉；
6. 参数 ±20% 扰动下结论不翻转。

### 15.4 参数扫描

- `k_atr ∈ {1.0, 1.2, 1.5}`；
- `entry_sigma_frac ∈ {0.12, 0.18, 0.25}`；
- `levels_per_rung ∈ {3, 5, 7}`；
- `extreme_lookback_bars ∈ {30, 60, 120}`、`extreme_quantile ∈ {0.03, 0.05, 0.10}`；
- `rung_gap_atr ∈ {0.35, 0.45, 0.60}`；
- `lock_trigger_roe ∈ {8, 12, 16}`、`hedge_ratio ∈ {0.4, 0.6, 0.8}`；
- 杠杆对照：5x / 10x / 20x（不建议 100x）。

---

## 16. 待确认

1. **杠杆分组**：新策略是否单独建组（建议 5~10x）？还是继续用 `majors` 的 100x？
2. **`rung_count` / `n` / `B` 实盘值**：文档用 `4 / 1.0 / 5 USDT` 举例，实际预算需要你定。
3. **正态梯价位数量**：首仓 5 档、加仓 3~4 档是否合适？还是更密/更疏？
4. **锁仓是否默认开启**：锁仓能降回撤，但增加手续费和资金费；是否作为默认风控，还是仅在高波动时启用？
5. **逆势侧是否保留**：当前允许但限权；若你希望更纯粹，可设为 0（只做顺 EMA/MACD 方向）。
6. **极值轨参数**：`extreme_lookback_bars=60`、`extreme_quantile=0.05`、`ext_buff=0.05×ATR` 是否符合你的挂单习惯？你一般看多少根 K 线的极值？
7. **指标周期**：15m 结构 + 1m 执行是否合适？还是 5m 结构 + 1m 执行？
8. **数据缺失策略**：量能缺失时 fail closed，还是允许只用影线确认？

---

## 17. 结论

- 这套系统的核心不是“马丁”，而是**阻力带是否有效 + 极值轨是否可靠 + 价位分布是否合理 + 风险是否可控**。
- 阻力带负责“能不能做”，极值轨负责“挂在哪”；两者不一致就不做，不追着新极值挂单。
- 正态分布价位梯解决“同一价格挂单、错过或赶早”的问题；伪马丁只负责在结构未失效时摊平成本。
- 锁仓只用于“带仍有效但回撤过深”的场景；带失效必须止损，不能锁仓抗单。
- 大波动时先撤单、再减仓/锁仓，禁止新增加仓。
- 建议先实现“单价格 vs 正态梯”的对照回测，再逐步加入伪马丁、锁仓和顺势加仓。
