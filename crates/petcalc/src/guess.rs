//! 從五項取整能力反推出每軸可行的檔次、隨機檔與配點，然後聯立檢查總和與能力。
//! 同一組實檔、隨機檔、配點只計一次機率。

use crate::bp::{fix_pos, Bp, Stat, AXES, PROP_BASE};
use crate::grow::{Capture, GrowRange, LossBounds, RandomBounds, RANDOM_POOL};
use crate::matrix::{lu_solve, M_BP};
use crate::tolerance::{observer_offsets, TOL_MAX};

/// 觀測到的寵物：等級 ＋ 五項能力（顯示順序 血魔攻防敏）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub lvl: i32,
    pub hp: i64,
    pub mp: i64,
    pub atk: i64,
    pub def: i64,
    pub agi: i64,
}

impl Target {
    pub const fn new(lvl: i32, hp: i64, mp: i64, atk: i64, def: i64, agi: i64) -> Self {
        Self {
            lvl,
            hp,
            mp,
            atk,
            def,
            agi,
        }
    }

    /// 能力順序 `[生命, 魔力, 攻擊, 防禦, 敏捷]`。
    #[inline]
    pub const fn to_array(self) -> [i64; AXES] {
        [self.hp, self.mp, self.atk, self.def, self.agi]
    }

    /// 每項 +1 —— 用來算 BP 上界（觀測值是向下取整的，真值落在 `[n, n+1)`）。
    #[inline]
    pub const fn plus_one(self) -> Self {
        Self::new(
            self.lvl,
            self.hp + 1,
            self.mp + 1,
            self.atk + 1,
            self.def + 1,
            self.agi + 1,
        )
    }
}

/// 比對模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatchMode {
    /// 取整後整數精確相等 —— 與 cg-pet-calc 一致，可用於差分測試。
    Exact,
    /// 不規則檔次按等級差搜尋百分之一 BP 的修正量。
    #[default]
    Observer,
    /// 全軸一律放寬 ±容差。**移植版自己的延伸，不是原程式的行為**，
    Tolerant,
    /// 由緊到鬆依序試 [`MatchMode::Exact`] → [`MatchMode::Observer`]
    /// → [`MatchMode::Tolerant`]，第一個有解的就回傳。
    Auto,
}

/// 精確和寬鬆模式的隨機檔搜尋策略。魔觀直接列舉可行區間。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RandomSearch {
    /// 用反矩陣代數估計後，在 ±`radius` 鄰域列舉（cg-pet-calc 的作法）。
    ///
    /// 快，但估計偏掉時會漏解 —— 而估計最容易偏的正是病態的野寵高等案例。
    Ball { radius: i32 },
    /// 窮舉所有總和為 10 的 5 元組（C(14,4) = 1001 組）。完備但慢。
    Exhaustive,
}

impl Default for RandomSearch {
    fn default() -> Self {
        Self::Ball { radius: 1 }
    }
}

/// 加點限制：逐軸的 `[下界, 上界]`，軸順序 `[HP, ATK, DEF, AGI, MP]`。
///
/// 指定加點與混加共用逐軸上下界。「智」另按配點軸數搜尋，「野」另依系別計算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManualBounds([[i32; 2]; AXES]);

impl Default for ManualBounds {
    fn default() -> Self {
        Self::free()
    }
}

impl ManualBounds {
    /// 逐軸 `[下界, 上界]`。
    pub const fn new(bounds: [[i32; 2]; AXES]) -> Self {
        Self(bounds)
    }

    /// 不限制 —— 運算模式「智」「野」。
    pub const fn free() -> Self {
        Self([[0, i32::MAX]; AXES])
    }

    /// 完全不加點 —— 運算模式「無」。
    ///
    /// 通常還要搭配 `not_order_point = lvl - 1`（點數是沒花掉，不是不存在）。
    pub const fn zero() -> Self {
        Self([[0, 0]; AXES])
    }

    /// 全部加在同一軸 —— 運算模式「體／力／防／敏／魔」。
    pub fn single(axis: usize) -> Self {
        let mut b = [[0, 0]; AXES];
        if axis < AXES {
            b[axis] = [0, i32::MAX];
        }
        Self(b)
    }

    /// 逐軸指定確切點數 —— 加點方式「指定加點」。
    pub fn fixed(points: [i32; AXES]) -> Self {
        Self(std::array::from_fn(|i| [points[i], points[i]]))
    }

    /// 只在選定的軸之間分配 —— 加點方式「混加」。
    pub fn mixed(axes: [bool; AXES]) -> Self {
        Self(std::array::from_fn(|i| {
            if axes[i] {
                [0, i32::MAX]
            } else {
                [0, 0]
            }
        }))
    }

    #[inline]
    pub fn lo(&self, axis: usize) -> i32 {
        self.0[axis][0]
    }

    #[inline]
    pub fn hi(&self, axis: usize) -> i32 {
        self.0[axis][1]
    }

    /// 這組加點是否合法。
    pub fn allows(&self, manual: [i32; AXES]) -> bool {
        (0..AXES).all(|i| manual[i] >= self.lo(i) && manual[i] <= self.hi(i))
    }

    /// 下界總和 —— 小於它的加點總數必定無解。
    pub fn min_total(&self) -> i32 {
        (0..AXES).map(|i| self.lo(i)).sum()
    }
}

/// 推算參數。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GuessOptions {
    /// 不計入手動配點的等級數。
    pub not_order_point: i32,
    /// 指定實際檔次（跳過 3125 組列舉，只驗這一組）。
    pub target_grow: Option<GrowRange>,
    pub mode: MatchMode,
    pub random: RandomSearch,
    /// 加點的逐軸上下界。預設 [`ManualBounds::free`]（不限制）。
    pub manual: ManualBounds,
    /// 「智」未指定配點時，先查未加點及單軸配點，皆無解才查混點。
    pub smart: bool,
    /// 野寵在幾級入手。
    pub wild_level: Option<i32>,
    /// 入手當下的觀測能力（野寵的「使用入手能力」）。`None` 代表不比對。
    ///
    /// 野寵在 N 級被抓到時，1→N 的成長由系別決定、玩家一點也沒加
    /// （＝ `not_order_point = N - 1`），所以**入手當下的能力只由實際檔次與
    /// 隨機檔決定**，加點這一項完全不在裡面。
    ///
    /// 於是同一組 `(實際檔次, 隨機檔)` 必須同時吻合入手能力與當前能力 ——
    /// 這是一條很強的額外約束：當前能力那條式子有加點可以吸收誤差，入手那條
    /// 沒有，所以隨機檔常常被直接壓到唯一。這正是原程式「入手等級 ＋ 入手能力」
    /// 這組欄位存在的理由（`CLAUDE.md` §4.3）。
    pub catch: Option<Target>,
    /// 逐軸的掉檔範圍 —— 原程式的「檔次範圍」欄位。
    ///
    /// 預設 [`LossBounds::default`]（每軸 0..=4）＝ 先前寫死的行為。
    pub loss: LossBounds,
    /// 逐軸的隨機檔範圍 —— 原程式的「隨機檔範圍」欄位。
    ///
    /// 預設 [`RandomBounds::default`]（每軸 0..=10）＝ 只受總和為 10 限制。
    pub random_bounds: RandomBounds,
    /// 找到這麼多組解就停。`0` 代表不設限。
    pub limit: usize,
    /// 指定 Observer 修正幅度或 Tolerant 能力容差。
    pub tolerance: Option<f64>,
}

impl GuessOptions {
    fn offsets(self, mode: MatchMode, tier: i32, span: i32) -> [i32; 2] {
        if mode != MatchMode::Observer {
            return [0, 0];
        }
        observer_offsets(tier, span, self.tolerance)
    }
}

/// 一組推算結果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Candidate {
    pub capture: Option<Capture>,
    /// 推出來的實際檔次。
    pub grow: GrowRange,
    /// 加點分布，軸順序 `[HP, ATK, DEF, AGI, MP]`。
    pub manual: [i32; AXES],
    /// 隨機檔分布，總和 10。
    pub random: [i32; AXES],
    /// 對應的 BP。
    pub bp: Bp,
    /// 由 `bp` 正算回去的能力值（含精神／回復 —— cg-pet-calc 會把這兩項丟掉）。
    pub stat: Stat,
    /// 總掉檔數 = 圖鑑總檔次 − 實際總檔次。
    pub lost_bp: i32,
    /// 逐軸的可能掉檔範圍 `[min, max]`。
    pub possible_lost: [[i32; 2]; AXES],
    /// 是否靠容差才成立（[`MatchMode::Exact`] 下恆為 `false`）。
    pub approximate: bool,
}

/// [`solve`] 的完整輸出。
#[derive(Debug, Clone, PartialEq)]
pub struct GuessOutcome {
    pub candidates: Vec<Candidate>,
    /// 實際生效的比對模式（`Auto` 會在這裡具體化成 `Exact` 或 `Tolerant`）。
    pub mode: MatchMode,
    /// 實際使用的加點總數。第一階段用 `lvl-1-not_order_point`，
    /// 無解時會退回 `0` 重試，這裡記錄最後成功的那個。
    pub point: i32,
}

/// 推算：給定圖鑑檔次與觀測能力，找出所有自洽的 `(檔次, 加點, 隨機檔)`。
///
/// 魔觀先決定要查哪一批配點，Auto 則在各比對模式之間依序重試。
pub fn solve(catalog: GrowRange, target: Target, opts: GuessOptions) -> GuessOutcome {
    let full_point = target.lvl - 1 - opts.not_order_point;

    let modes = match opts.mode {
        MatchMode::Auto => &[MatchMode::Exact, MatchMode::Observer, MatchMode::Tolerant][..],
        _ => std::slice::from_ref(&opts.mode),
    };
    for &mode in modes {
        if let (MatchMode::Observer, Some(level)) = (mode, opts.wild_level) {
            let point = target.lvl - level;
            let mut candidates = Vec::new();
            for class in 0..=5 {
                let capture = Some(Capture { level, class });
                let remaining = GuessOptions {
                    limit: opts.limit.saturating_sub(candidates.len()),
                    ..opts
                };
                candidates.extend(search(
                    catalog, target, point, mode, remaining, AXES, capture,
                ));
                if level == 1 || (opts.limit > 0 && candidates.len() >= opts.limit) {
                    break;
                }
            }
            if !candidates.is_empty() || opts.mode != MatchMode::Auto {
                return GuessOutcome {
                    candidates,
                    mode,
                    point,
                };
            }
            continue;
        }
        let smart =
            opts.smart && mode == MatchMode::Observer && opts.manual == ManualBounds::free();
        if smart && full_point > 0 {
            let mut candidates = search(catalog, target, 0, mode, opts, 0, None);
            let mut point = 0;
            if opts.limit == 0 || candidates.len() < opts.limit {
                let mut single = search(
                    catalog,
                    target,
                    full_point,
                    mode,
                    GuessOptions {
                        limit: opts.limit.saturating_sub(candidates.len()),
                        ..opts
                    },
                    1,
                    None,
                );
                if !single.is_empty() {
                    point = full_point;
                    single.sort_by_key(|c| c.manual.iter().position(|&p| p > 0));
                    candidates.extend(single);
                }
            }
            if !candidates.is_empty() {
                return GuessOutcome {
                    candidates,
                    mode,
                    point,
                };
            }
        }
        let last = (0..AXES).filter(|&i| opts.manual.hi(i) > 0).count();
        let first = if smart && full_point > 0 { 2 } else { last };
        for max_axes in first..=last {
            for point in [full_point, 0] {
                if point >= 0 {
                    let candidates = search(catalog, target, point, mode, opts, max_axes, None);
                    if !candidates.is_empty() {
                        return GuessOutcome {
                            candidates,
                            mode,
                            point,
                        };
                    }
                }
                if full_point == 0 || mode == MatchMode::Observer {
                    break;
                }
            }
        }
    }

    GuessOutcome {
        candidates: Vec::new(),
        mode: if opts.mode == MatchMode::Auto {
            MatchMode::Tolerant
        } else {
            opts.mode
        },
        point: full_point,
    }
}

type Columns = [[f64; AXES]; AXES];

fn inverse_columns() -> Columns {
    std::array::from_fn(|col| {
        let mut unit = [0.; AXES];
        unit[col] = 1.;
        lu_solve(M_BP, unit).unwrap()
    })
}

/// 用係數正負取五維方盒在各 BP 軸上的投影。
fn bp_intervals(target: Target, slack: f64, columns: &Columns) -> [[f64; 2]; AXES] {
    let center = target.to_array().map(|v| (v - PROP_BASE) as f64 + 0.5);
    let mid = lu_solve(M_BP, center).unwrap();
    let mut radius = [0.; AXES];
    for inverse in columns {
        for i in 0..AXES {
            radius[i] += inverse[i].abs() * (0.50005 + slack);
        }
    }
    std::array::from_fn(|i| [mid[i] - radius[i], mid[i] + radius[i]])
}

#[derive(Clone, Copy, Default)]
struct Axis {
    tier: i32,
    random: i32,
    manual: i32,
    bp: f64,
    // 修正量以百分之一 BP 計。候選表保留原始 BP，修正只用來判定可行性。
    delta: [i32; 2],
}

struct Search {
    columns: Columns,
    catalog: GrowRange,
    opts: GuessOptions,
    mode: MatchMode,
    target: Target,
    axes: [Vec<Axis>; AXES],
    hits: Vec<Candidate>,
    span: i32,
    max_axes: usize,
    capture: Option<Capture>,
    repairs: std::collections::BTreeMap<[[i32; AXES]; 2], usize>,
}

impl Search {
    fn enumerate(&mut self, chosen: &mut [Axis; AXES], i: usize, random: i32, points: i32) {
        if i == AXES {
            if random == 0 && points == 0 {
                self.check(*chosen);
            }
            return;
        }
        for k in 0..self.axes[i].len() {
            if self.opts.limit != 0 && self.hits.len() >= self.opts.limit {
                return;
            }
            let a = self.axes[i][k];
            if a.manual > 0 && chosen[..i].iter().filter(|x| x.manual > 0).count() >= self.max_axes
            {
                continue;
            }
            if a.random <= random && a.manual <= points {
                chosen[i] = a;
                self.enumerate(chosen, i + 1, random - a.random, points - a.manual);
            }
        }
    }

    fn check(&mut self, axes: [Axis; AXES]) {
        let rate = self.opts.target_grow.unwrap_or(self.catalog).bprate;
        let grow = GrowRange::from_array(axes.map(|a| a.tier), rate);
        let random = axes.map(|a| a.random);
        let manual = axes.map(|a| a.manual);
        let bp = Bp::from_array(axes.map(|a| a.bp));
        // 原版在四軸以上不規則且升了至少 25 級時，同組實檔及配點只收前兩組修正解。
        // 隨機檔逐軸遞增列舉，仍須繼續檢查後續的精確解。
        let key = [grow.to_array(), manual];
        let capped = self.mode == MatchMode::Observer
            && self.span >= 25
            && axes.iter().filter(|a| a.delta != [0, 0]).count() >= 4;
        if capped
            && self.repairs.get(&key).copied().unwrap_or(0) >= 2
            && !stats_equal(bp, self.target.to_array())
        {
            return;
        }
        let Some(mut approximate) = self.matches(self.target, bp, axes.map(|a| a.delta)) else {
            return;
        };
        if let Some(catch) = self.opts.catch {
            let initial = grow.bp_from_capture(catch.lvl, random, [0; AXES], self.capture);
            let limits = grow.to_array().map(|g| {
                self.opts.offsets(
                    self.mode,
                    g,
                    if self.capture.is_some() {
                        0
                    } else {
                        catch.lvl - 1
                    },
                )
            });
            let Some(adjusted) = self.matches(catch, initial, limits) else {
                return;
            };
            approximate |= adjusted;
        }
        if capped && approximate {
            *self.repairs.entry(key).or_default() += 1;
        }
        self.hits.push(Candidate {
            capture: self.capture,
            grow,
            manual,
            random,
            bp,
            stat: bp.calc_real_num(),
            lost_bp: self.catalog.sum() - grow.sum(),
            possible_lost: possible_lost_range(grow, self.catalog),
            approximate,
        });
    }

    fn matches(&self, target: Target, bp: Bp, delta: [[i32; 2]; AXES]) -> Option<bool> {
        let v = bp.to_array();
        let t = target.to_array();
        let residual = std::array::from_fn(|s| raw_stat(&v, s) - (t[s] - PROP_BASE) as f64);
        if self.mode == MatchMode::Tolerant {
            let tol = self.opts.tolerance.unwrap_or(TOL_MAX);
            return residual
                .iter()
                .all(|&x| x >= -tol && x < 1. + tol)
                .then_some(true);
        }
        if stats_equal(bp, t) {
            return Some(false);
        }
        if self.mode != MatchMode::Observer {
            return None;
        }
        let span = f64::from(self.span);
        if self.opts.tolerance.is_none() && span > 0. {
            let down = (0.01 + span / 400.).max(0.02).min(span / 100.);
            let up = (0.01 + span / 600.).max(0.03).min(span / 200.);
            for (s, gain) in [8., 10., 2.7, 3., 2.].into_iter().enumerate() {
                if residual[s] >= 1. + down * gain || residual[s] <= -up * gain {
                    return None;
                }
            }
        }
        // 原版的修正迴圈按血攻防敏魔取反矩陣的「欄」，與初步反推 BP 的列不同。
        // 先把偏移區間朝零截成百分之一 BP，再和檔次允許的範圍相交。
        let order = [0, 2, 3, 4, 1];
        let mut delta = delta;
        for (i, &col) in order.iter().enumerate() {
            if delta[i] == [0, 0] {
                continue;
            }
            let mut lo = 0.;
            let mut hi = 0.;
            for (j, &stat) in order.iter().enumerate() {
                let k = self.columns[col][j];
                let base = -residual[stat] * k;
                lo += base + k.min(0.);
                hi += base + k.max(0.);
            }
            delta[i][0] = delta[i][0].max((lo * 100.) as i32);
            delta[i][1] = delta[i][1].min((hi * 100.) as i32);
            if delta[i][0] > delta[i][1] {
                return None;
            }
        }
        adjustable(residual, &delta, 0).then_some(true)
    }
}

// 同一個偏移必須同時滿足所有能力。用還沒選的軸能提供的最小、最大貢獻
// 縮小本軸的整數區間，找到一個可行點就停，避免把同一組隨機檔重複計權。
fn adjustable(residual: [f64; AXES], delta: &[[i32; 2]; AXES], i: usize) -> bool {
    if i == AXES {
        return residual.iter().all(|&x| fix_pos(x) == 0);
    }
    let [mut lo, mut hi] = delta[i];
    for s in 0..AXES {
        let scale = M_BP[s][i] / 100.;
        let mut min = residual[s];
        let mut max = min;
        for j in i + 1..AXES {
            min += M_BP[s][j] * f64::from(delta[j][0]) / 100.;
            max += M_BP[s][j] * f64::from(delta[j][1]) / 100.;
        }
        lo = lo.max(((-0.00005 - max) / scale).floor() as i32);
        hi = hi.min(((1. - min) / scale).ceil() as i32);
        if lo > hi {
            return false;
        }
    }
    (lo..=hi).rev().any(|d| {
        let next = std::array::from_fn(|s| residual[s] + M_BP[s][i] * f64::from(d) / 100.);
        adjustable(next, delta, i + 1)
    })
}

fn search(
    catalog: GrowRange,
    target: Target,
    point: i32,
    mode: MatchMode,
    opts: GuessOptions,
    max_axes: usize,
    capture: Option<Capture>,
) -> Vec<Candidate> {
    let slack = if mode == MatchMode::Tolerant {
        opts.tolerance.unwrap_or(TOL_MAX)
    } else {
        0.
    };
    let columns = inverse_columns();
    let bounds = bp_intervals(target, slack, &columns);
    let rate = opts.target_grow.unwrap_or(catalog).bprate;
    let span = target.lvl - capture.map_or_else(|| opts.catch.map_or(1, |c| c.lvl), |c| c.level);
    let mut axes = std::array::from_fn(|_| Vec::new());
    for i in 0..AXES {
        let [lo, hi] = bounds[i];
        let [r0, r1] = opts.random_bounds.axis(i);
        let top = catalog.to_array()[i];
        let [d0, d1] = opts.loss.axis(i);
        let losses = match opts.target_grow {
            Some(g) => {
                let d = top - g.to_array()[i];
                d..=d
            }
            None => d0..=d1,
        };
        for loss in losses {
            let tier = top - loss;
            if tier < 0 || loss < 0 {
                continue;
            }
            let delta = opts.offsets(mode, tier, span);
            let min_bp = lo - f64::from(delta[1]) / 100.;
            // 原版先用反推區間限制隨機檔，再做百分之一 BP 的聯立比對。
            // 餘一檔的負向修正不會擴大隨機檔上限。
            let max_bp = if mode == MatchMode::Observer && tier % 5 == 1 {
                hi + 0.01
            } else {
                hi - f64::from(delta[0]) / 100.
            };
            for random in r0..=r1 {
                let base = if mode == MatchMode::Observer {
                    crate::grow::axis_bp(tier, target.lvl, rate, random, 0, capture)
                } else {
                    f64::from(tier) * rate
                        + crate::full_rate_or_zero(tier) * f64::from(target.lvl - 1)
                        + f64::from(random) * rate
                };
                let start = opts.manual.lo(i).max((min_bp - base).ceil() as i32);
                let end = point
                    .min(opts.manual.hi(i))
                    .min((max_bp - base).floor() as i32);
                for manual in start..=end {
                    let mut bp = base + f64::from(manual);
                    if mode == MatchMode::Observer && max_axes >= 2 && point > 0 {
                        bp = (bp * 10000.).round().div_euclid(100.) / 100.;
                    }
                    if let RandomSearch::Ball { radius } = opts.random {
                        if mode != MatchMode::Observer && i < AXES - 1 && rate > 0. {
                            let seed = ((lo + hi) * 0.5 - base - f64::from(manual)) / rate;
                            if crate::bp::js_round(seed).abs() > f64::from(radius) {
                                continue;
                            }
                        }
                    }
                    axes[i].push(Axis {
                        tier,
                        random,
                        manual,
                        bp,
                        delta,
                    });
                }
            }
        }
        if axes[i].is_empty() {
            return Vec::new();
        }
    }
    let mut search = Search {
        columns,
        catalog,
        opts,
        mode,
        target,
        axes,
        hits: Vec::new(),
        span,
        max_axes,
        capture,
        repairs: Default::default(),
    };
    search.enumerate(&mut [Axis::default(); AXES], 0, RANDOM_POOL, point);
    // 原版進入下一組配點前才檢查 150 筆門檻，最後一組要完整保留。
    if mode == MatchMode::Observer && max_axes >= 2 && point > 0 {
        search
            .hits
            .sort_by_key(|c| (c.grow.to_array(), c.manual, c.random));
        if search.hits.len() > 150 {
            let last = search.hits[149];
            let n = search.hits[150..]
                .iter()
                .take_while(|c| c.grow == last.grow && c.manual == last.manual)
                .count();
            search.hits.truncate(150 + n);
        }
    }
    search.hits
}

/// 由 BP 正算出第 `s` 項能力的原始浮點值（取整前）。
#[inline]
fn raw_stat(v: &[f64; AXES], s: usize) -> f64 {
    let row = &M_BP[s];
    row[0] * v[0] + row[1] * v[1] + row[2] * v[2] + row[3] * v[3] + row[4] * v[4]
}

/// 五項能力取整後是否與觀測值完全相等 —— 原程式比對能力值走的就是這條。
fn stats_equal(bp: Bp, t: [i64; AXES]) -> bool {
    let v = bp.to_array();
    (0..AXES).all(|s| fix_pos(raw_stat(&v, s)) + PROP_BASE == t[s])
}

/// 走訪所有總和為 [`RANDOM_POOL`] 的 5 元組，共 C(14,4) = 1001 組。
pub fn for_each_random_tuple(f: impl FnMut([i32; AXES])) {
    for_each_random_tuple_within(RandomBounds::default(), f);
}

/// [`for_each_random_tuple`] 的逐軸界限版 —— 對應原程式的「隨機檔範圍」。
///
/// 總和恆為 [`RANDOM_POOL`] 這個條件不受界限影響，界限只是再把各軸夾窄。
/// 傳 [`RandomBounds::default`] 與 `for_each_random_tuple` 完全等價。
pub fn for_each_random_tuple_within(b: RandomBounds, mut f: impl FnMut([i32; AXES])) {
    // 每層的上界同時受「該軸自己的上界」與「剩餘點數」約束；下界則要扣掉
    // 後面各軸的下界總和，否則會走訪到湊不滿 10 的分支再白白丟掉。
    let need_after: [i32; AXES] =
        std::array::from_fn(|i| ((i + 1)..AXES).map(|j| b.axis(j)[0]).sum());

    let cap = |axis: usize, left: i32| b.axis(axis)[1].min(left - need_after[axis]);

    for r0 in b.axis(0)[0]..=cap(0, RANDOM_POOL) {
        let left1 = RANDOM_POOL - r0;
        for r1 in b.axis(1)[0]..=cap(1, left1) {
            let left2 = left1 - r1;
            for r2 in b.axis(2)[0]..=cap(2, left2) {
                let left3 = left2 - r2;
                for r3 in b.axis(3)[0]..=cap(3, left3) {
                    let r4 = left3 - r3;
                    if b.accepts(4, r4) {
                        f([r0, r1, r2, r3, r4]);
                    }
                }
            }
        }
    }
}

/// 逐軸的可能掉檔範圍 `[min, max]`。移植自 cg-pet-calc 的 `possibleLostRange`。
///
/// ⚠️ 上游有兩處可疑的地方，這裡**照原樣移植**以維持行為一致：
/// 1. `const min = maxBP[i] - 5` 算了但沒用到。
/// 2. `otherOverbase = sumSureBase - thisoverBase` 裡，`sumSureBase` 是夾過
///    下限 0 的總和，`thisoverBase` 卻是沒夾的原值；當該軸沒有超過圖鑑值時
///    （`thisoverBase < 0`）相減會把差值加回去，看起來不是本意。
pub fn possible_lost_range(grow: GrowRange, catalog: GrowRange) -> [[i32; 2]; AXES] {
    const MAX_BASE_POS: i32 = 10;

    let g = grow.to_array();
    let max_bp = catalog.to_array();

    let sum_sure_base: i32 = (0..AXES).map(|i| (g[i] - max_bp[i]).max(0)).sum();

    std::array::from_fn(|i| {
        let this_over_base = g[i] - max_bp[i];
        let other_over_base = sum_sure_base - this_over_base;
        let local_max = MAX_BASE_POS - other_over_base;
        [
            (max_bp[i] - g[i]).max(0),
            (max_bp[i] + local_max - g[i]).min(crate::grow::MAX_LOST_PER_AXIS),
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grow::DEFAULT_BPRATE;

    /// 由已知的 (檔次, 加點, 隨機檔) 正算出能力，再推回去，必須找得到原解。
    fn round_trip(
        grow: GrowRange,
        lvl: i32,
        manual: [i32; AXES],
        random: [i32; AXES],
    ) -> (Target, GuessOutcome) {
        let s = grow.bp_at(lvl, random, manual).calc_real_num();
        let target = Target::new(lvl, s.hp, s.mp, s.atk, s.def, s.agi);

        let point: i32 = manual.iter().sum();
        let opts = GuessOptions {
            not_order_point: lvl - 1 - point,
            ..Default::default()
        };
        (target, solve(grow, target, opts))
    }

    fn contains_solution(o: &GuessOutcome, manual: [i32; AXES], random: [i32; AXES]) -> bool {
        o.candidates
            .iter()
            .any(|c| c.manual == manual && c.random == random)
    }

    #[test]
    fn random_tuples_are_exactly_1001() {
        let mut n = 0;
        let mut all_sum_10 = true;
        for_each_random_tuple(|r| {
            n += 1;
            if r.iter().sum::<i32>() != RANDOM_POOL || r.iter().any(|&v| v < 0) {
                all_sum_10 = false;
            }
        });
        // C(10+4, 4) = 1001
        assert_eq!(n, 1001);
        assert!(all_sum_10);
    }

    #[test]
    fn recovers_a_level_one_pet() {
        let grow = GrowRange::new(20, 15, 12, 10, 18, DEFAULT_BPRATE);
        let random = [3, 2, 2, 2, 1];
        let (_, o) = round_trip(grow, 1, [0; AXES], random);
        assert!(!o.candidates.is_empty(), "1 級寵應該推得出來");
        assert!(contains_solution(&o, [0; AXES], random));
    }

    #[test]
    fn recovers_a_mid_level_pet_with_manual_points() {
        let grow = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let manual = [10, 5, 0, 3, 2];
        let random = [2, 2, 2, 2, 2];
        let (_, o) = round_trip(grow, 30, manual, random);
        assert!(!o.candidates.is_empty(), "無解");
        assert!(contains_solution(&o, manual, random), "找不到原本那組解");
    }

    /// 同一個觀測值，加上運算模式的限制之後，解必須是原本那批的**子集**
    /// —— 限制只能砍掉解，不能變出新的。
    #[test]
    fn manual_bounds_only_ever_shrink_the_solution_set() {
        let grow = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let manual = [12, 0, 0, 0, 0]; // 運算模式「體」：全加體力
        let random = [2, 2, 2, 2, 2];
        let (target, free) = round_trip(grow, 13, manual, random);
        assert!(
            contains_solution(&free, manual, random),
            "不限制時就該找得到"
        );

        let opts = GuessOptions {
            manual: ManualBounds::single(0),
            mode: free.mode,
            ..Default::default()
        };
        let bounded = solve(grow, target, opts);

        assert!(
            !bounded.candidates.is_empty(),
            "限制成「全加體力」之後反而無解"
        );
        assert!(
            contains_solution(&bounded, manual, random),
            "正解被限制擋掉了"
        );
        assert!(
            bounded.candidates.len() <= free.candidates.len(),
            "限制之後解變多了：{} > {}",
            bounded.candidates.len(),
            free.candidates.len()
        );
        for c in &bounded.candidates {
            assert_eq!(
                &c.manual[1..],
                &[0, 0, 0, 0],
                "非體力軸不該有加點：{:?}",
                c.manual
            );
        }
    }

    /// 「指定加點」把加點釘死成一組，解裡的加點就只能是那一組。
    #[test]
    fn fixed_manual_pins_every_axis() {
        let grow = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let manual = [4, 3, 2, 2, 1];
        let random = [2, 2, 2, 2, 2];
        let (target, _) = round_trip(grow, 13, manual, random);

        let o = solve(
            grow,
            target,
            GuessOptions {
                manual: ManualBounds::fixed(manual),
                ..Default::default()
            },
        );
        assert!(!o.candidates.is_empty(), "指定成正解本身卻無解");
        for c in &o.candidates {
            assert_eq!(c.manual, manual);
        }

        // 指定成別組就該一無所獲
        let wrong = solve(
            grow,
            target,
            GuessOptions {
                manual: ManualBounds::fixed([12, 0, 0, 0, 0]),
                ..Default::default()
            },
        );
        assert!(wrong.candidates.is_empty(), "指定了錯的加點卻還有解");
    }

    /// 「混加」只放行選定的軸。
    #[test]
    fn mixed_manual_restricts_to_the_selected_axes() {
        let grow = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let manual = [6, 6, 0, 0, 0];
        let random = [2, 2, 2, 2, 2];
        let (target, _) = round_trip(grow, 13, manual, random);

        let o = solve(
            grow,
            target,
            GuessOptions {
                manual: ManualBounds::mixed([true, true, false, false, false]),
                ..Default::default()
            },
        );
        assert!(
            contains_solution(&o, manual, random),
            "混加體＋力找不到正解"
        );
        for c in &o.candidates {
            assert_eq!(
                &c.manual[2..],
                &[0, 0, 0],
                "沒選的軸不該有加點：{:?}",
                c.manual
            );
        }
    }

    #[test]
    fn manual_bounds_constructors_agree_with_allows() {
        assert!(ManualBounds::free().allows([99, 0, 3, 0, 7]));
        assert!(ManualBounds::zero().allows([0; AXES]));
        assert!(!ManualBounds::zero().allows([1, 0, 0, 0, 0]));
        assert!(ManualBounds::single(2).allows([0, 0, 40, 0, 0]));
        assert!(!ManualBounds::single(2).allows([0, 1, 39, 0, 0]));
        assert!(ManualBounds::fixed([1, 2, 3, 4, 5]).allows([1, 2, 3, 4, 5]));
        assert!(!ManualBounds::fixed([1, 2, 3, 4, 5]).allows([1, 2, 3, 4, 6]));
        assert_eq!(ManualBounds::fixed([1, 2, 3, 4, 5]).min_total(), 15);
        assert_eq!(ManualBounds::free().min_total(), 0);

        let m = ManualBounds::mixed([false, true, false, true, false]);
        assert!(m.allows([0, 5, 0, 5, 0]));
        assert!(!m.allows([1, 5, 0, 4, 0]));
    }

    /// 下界總和超過可分配點數時要乾脆地回無解，而不是進迴圈亂算。
    #[test]
    fn impossible_bounds_return_nothing() {
        let grow = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let (target, _) = round_trip(grow, 5, [4, 0, 0, 0, 0], [2, 2, 2, 2, 2]);
        // 5 級只有 4 點，卻要求每軸至少 3 點
        let o = solve(
            grow,
            target,
            GuessOptions {
                manual: ManualBounds::fixed([3, 3, 3, 3, 3]),
                ..Default::default()
            },
        );
        assert!(o.candidates.is_empty());
    }

    /// 高檔次（cg-pet-calc 舊表查不到的區段）也要推得動。
    #[test]
    fn recovers_a_high_tier_pet() {
        let grow = GrowRange::new(60, 55, 70, 48, 52, DEFAULT_BPRATE);
        let random = [2, 2, 2, 2, 2];
        let (_, o) = round_trip(grow, 40, [0; AXES], random);
        assert!(!o.candidates.is_empty(), "高檔次寵推不出來");
        assert!(contains_solution(&o, [0; AXES], random));
    }

    /// 推出來的每一組解，正算回去都必須等於觀測值 —— 這是自洽性的底線。
    #[test]
    fn every_candidate_reproduces_the_observed_stats() {
        let grow = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let (target, o) = round_trip(grow, 30, [10, 5, 0, 3, 2], [2, 2, 2, 2, 2]);
        assert!(!o.candidates.is_empty());
        for c in &o.candidates {
            if c.approximate {
                continue; // 容差解允許差一格
            }
            assert_eq!(
                [c.stat.hp, c.stat.mp, c.stat.atk, c.stat.def, c.stat.agi],
                target.to_array(),
                "候選解 {:?} 正算回去對不上",
                c
            );
        }
    }

    /// 隨機檔恆為合法的 5 元組。
    #[test]
    fn every_candidate_has_a_legal_random_tuple() {
        let grow = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let (_, o) = round_trip(grow, 30, [10, 5, 0, 3, 2], [2, 2, 2, 2, 2]);
        for c in &o.candidates {
            assert_eq!(
                c.random.iter().sum::<i32>(),
                RANDOM_POOL,
                "隨機檔總和不是 10: {:?}",
                c.random
            );
            assert!(c.random.iter().all(|&r| (0..=RANDOM_POOL).contains(&r)));
            assert!(c.manual.iter().all(|&m| m >= 0));
        }
    }

    /// 窮舉法找到的解必須是 ±1 鄰域法的超集合。
    #[test]
    fn exhaustive_search_finds_at_least_as_much_as_the_ball() {
        let grow = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let at = grow.calc_bp_at_level(30, None);
        let base = at.base_bp.to_array();
        let random = [4, 1, 0, 3, 2];
        let x: [f64; AXES] = std::array::from_fn(|i| base[i] + grow.bprate * f64::from(random[i]));
        let s = Bp::from_array(x).calc_real_num();
        let target = Target::new(30, s.hp, s.mp, s.atk, s.def, s.agi);

        let base_opts = GuessOptions {
            not_order_point: 29,
            ..Default::default()
        };
        let ball = solve(grow, target, base_opts);
        let exhaustive = solve(
            grow,
            target,
            GuessOptions {
                random: RandomSearch::Exhaustive,
                ..base_opts
            },
        );

        assert!(!exhaustive.candidates.is_empty(), "窮舉都找不到就是有 bug");
        for c in &ball.candidates {
            assert!(
                exhaustive
                    .candidates
                    .iter()
                    .any(|e| e.grow == c.grow && e.manual == c.manual && e.random == c.random),
                "鄰域法找到但窮舉沒找到：{:?}",
                c
            );
        }
        assert!(exhaustive.candidates.len() >= ball.candidates.len());
    }

    /// 指定檔次時只驗那一組，不跑 3125 列舉。
    #[test]
    fn target_grow_restricts_the_search() {
        let grow = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let random = [2, 2, 2, 2, 2];
        let at = grow.calc_bp_at_level(20, None);
        let base = at.base_bp.to_array();
        let x: [f64; AXES] = std::array::from_fn(|i| base[i] + grow.bprate * f64::from(random[i]));
        let s = Bp::from_array(x).calc_real_num();
        let target = Target::new(20, s.hp, s.mp, s.atk, s.def, s.agi);

        let o = solve(
            grow,
            target,
            GuessOptions {
                not_order_point: 19,
                target_grow: Some(grow),
                ..Default::default()
            },
        );
        assert!(!o.candidates.is_empty());
        assert!(o.candidates.iter().all(|c| c.grow == grow));
    }

    /// 容差模式必須是精確模式的超集合。
    #[test]
    fn tolerant_mode_is_a_superset_of_exact() {
        let grow = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let at = grow.calc_bp_at_level(25, None);
        let base = at.base_bp.to_array();
        let random = [2, 2, 2, 2, 2];
        let x: [f64; AXES] = std::array::from_fn(|i| base[i] + grow.bprate * f64::from(random[i]));
        let s = Bp::from_array(x).calc_real_num();
        let target = Target::new(25, s.hp, s.mp, s.atk, s.def, s.agi);

        let opts = GuessOptions {
            not_order_point: 24,
            ..Default::default()
        };
        let exact = solve(
            grow,
            target,
            GuessOptions {
                mode: MatchMode::Exact,
                ..opts
            },
        );
        let tolerant = solve(
            grow,
            target,
            GuessOptions {
                mode: MatchMode::Tolerant,
                ..opts
            },
        );

        assert!(!exact.candidates.is_empty());
        for c in &exact.candidates {
            assert!(
                tolerant
                    .candidates
                    .iter()
                    .any(|x| x.grow == c.grow && x.manual == c.manual && x.random == c.random),
                "精確解 {:?} 在容差模式下反而不見了",
                c
            );
        }
    }

    /// `limit` 是硬上限，**每個模式都要守**。
    ///
    /// 這裡逐模式跑過一遍是有原因的：上限原本只在「換下一組（檔次, 加點）」時檢查，
    /// 而同一組底下可能命中好幾組隨機檔 —— 命中越多超得越兇。`Exact` 剛好不會超，
    /// 所以這個洞在預設值是 `Auto`（先走 `Exact`）的時候一直沒被看見。
    #[test]
    fn limit_caps_the_result_count() {
        let grow = GrowRange::new(44, 21, 14, 12, 29, DEFAULT_BPRATE);
        let target = Target::new(1, 122, 102, 36, 33, 28);
        for mode in [
            MatchMode::Exact,
            MatchMode::Observer,
            MatchMode::Tolerant,
            MatchMode::Auto,
        ] {
            for limit in [1, 3, 5] {
                let o = solve(
                    grow,
                    target,
                    GuessOptions {
                        limit,
                        mode,
                        ..Default::default()
                    },
                );
                assert!(
                    o.candidates.len() <= limit,
                    "{mode:?} limit={limit} 沒生效：{}",
                    o.candidates.len()
                );
            }
        }
    }

    /// 預設界限走訪出來的元組必須跟改動前的 1001 組**逐項相同**。
    #[test]
    fn default_random_bounds_reproduce_the_old_1001_tuples() {
        let mut old = Vec::new();
        for r0 in 0..=RANDOM_POOL {
            for r1 in 0..=(RANDOM_POOL - r0) {
                for r2 in 0..=(RANDOM_POOL - r0 - r1) {
                    for r3 in 0..=(RANDOM_POOL - r0 - r1 - r2) {
                        old.push([r0, r1, r2, r3, RANDOM_POOL - r0 - r1 - r2 - r3]);
                    }
                }
            }
        }

        let mut new = Vec::new();
        for_each_random_tuple_within(RandomBounds::default(), |r| new.push(r));

        assert_eq!(old.len(), 1001);
        assert_eq!(old, new, "預設界限改變了隨機檔的列舉結果");
    }

    /// 收窄界限只會從那 1001 組裡篩，不會冒出總和不是 10 的東西。
    #[test]
    fn narrowed_random_bounds_stay_a_subset_that_still_sums_to_ten() {
        let b = RandomBounds::new([1, 0, 0, 0, 1], [3, 4, 4, 4, 3]);

        let mut all = Vec::new();
        for_each_random_tuple(|r| all.push(r));
        let expected: Vec<_> = all
            .into_iter()
            .filter(|r| (0..AXES).all(|i| b.accepts(i, r[i])))
            .collect();

        let mut got = Vec::new();
        for_each_random_tuple_within(b, |r| got.push(r));

        assert_eq!(got, expected, "界限版應等於「全部列舉再過濾」");
        assert!(!got.is_empty());
        assert!(got.iter().all(|r| r.iter().sum::<i32>() == RANDOM_POOL));
    }

    /// 條件矛盾時一組都不該吐出來（而不是吐出違反界限的東西）。
    #[test]
    fn contradictory_random_bounds_yield_nothing() {
        let b = RandomBounds::new([3, 3, 3, 3, 3], [10, 10, 10, 10, 10]);
        assert!(!b.is_satisfiable());
        let mut n = 0;
        for_each_random_tuple_within(b, |_| n += 1);
        assert_eq!(n, 0, "下界總和 15 湊不出 10，不該有解");
    }

    /// 逐軸釘死成 2 2 2 2 2 就只剩那一組 —— 「隨機檔已知」的常見情況。
    #[test]
    fn pinning_every_axis_leaves_exactly_one_tuple() {
        let mut got = Vec::new();
        for_each_random_tuple_within(RandomBounds::new([2; AXES], [2; AXES]), |r| got.push(r));
        assert_eq!(got, vec![[2, 2, 2, 2, 2]]);
    }

    /// 掉檔範圍逐軸都要落在 `0..=MAX_LOST_PER_AXIS` 之內。
    #[test]
    fn possible_lost_range_is_within_bounds() {
        let catalog = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        catalog.loop_range(|g| {
            let r = possible_lost_range(g, catalog);
            for (i, [lo, hi]) in r.iter().enumerate() {
                assert!(*lo >= 0, "軸 {i} 下界為負");
                assert!(*hi <= crate::grow::MAX_LOST_PER_AXIS, "軸 {i} 上界超過 4");
            }
        });
    }

    /// 沒掉檔時，逐軸的掉檔下界都是 0。
    #[test]
    fn possible_lost_range_is_zero_when_nothing_dropped() {
        let catalog = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let r = possible_lost_range(catalog, catalog);
        for [lo, _] in r {
            assert_eq!(lo, 0);
        }
    }

    // ── 入手能力 ────────────────────────────────────────────────────────────

    /// 某等級的能力值（正算）。
    fn stat_at(grow: GrowRange, lvl: i32, manual: [i32; AXES], random: [i32; AXES]) -> Stat {
        let base = grow.calc_bp_at_level(lvl, None).base_bp.to_array();
        let x: [f64; AXES] = std::array::from_fn(|i| {
            base[i] + grow.bprate * f64::from(random[i]) + f64::from(manual[i])
        });
        Bp::from_array(x).calc_real_num()
    }

    /// 一隻野寵：20 級被抓到，練到 40 級並把那 20 點配掉。
    ///
    /// 回傳 `(圖鑑檔次, 當前觀測, 入手觀測, 加點, 隨機檔, 不含入手能力的選項)`。
    fn wild_case() -> (
        GrowRange,
        Target,
        Target,
        [i32; AXES],
        [i32; AXES],
        GuessOptions,
    ) {
        let grow = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let random = [4, 1, 0, 3, 2];
        let manual = [8, 4, 3, 3, 2]; // 共 20 點 ＝ 40 - 1 - 19

        let now = stat_at(grow, 40, manual, random);
        let then = stat_at(grow, 20, [0; AXES], random); // 入手當下還沒加點

        let opts = GuessOptions {
            not_order_point: 19,
            random: RandomSearch::Exhaustive,
            ..Default::default()
        };
        (
            grow,
            Target::new(40, now.hp, now.mp, now.atk, now.def, now.agi),
            Target::new(20, then.hp, then.mp, then.atk, then.def, then.agi),
            manual,
            random,
            opts,
        )
    }

    /// 加上入手能力之後，正解還是要在解集合裡 —— 這條約束不能把真解濾掉。
    #[test]
    fn catch_stats_keep_the_true_solution() {
        let (grow, target, catch, manual, random, opts) = wild_case();
        let o = solve(
            grow,
            target,
            GuessOptions {
                catch: Some(catch),
                ..opts
            },
        );
        assert!(!o.candidates.is_empty(), "帶入手能力反而無解");
        assert!(
            contains_solution(&o, manual, random),
            "入手能力把正解濾掉了"
        );
    }

    /// 入手能力只能砍解，不能變出新解；而且要真的砍掉一些，否則這個欄位沒意義。
    #[test]
    fn catch_stats_only_ever_shrink_the_solution_set() {
        let (grow, target, catch, _, _, opts) = wild_case();
        let without = solve(grow, target, opts);
        let with = solve(
            grow,
            target,
            GuessOptions {
                catch: Some(catch),
                ..opts
            },
        );

        assert!(!without.candidates.is_empty());
        for c in &with.candidates {
            assert!(
                without
                    .candidates
                    .iter()
                    .any(|w| w.grow == c.grow && w.manual == c.manual && w.random == c.random),
                "帶入手能力後冒出原本沒有的解：{c:?}"
            );
        }
        assert!(
            with.candidates.len() < without.candidates.len(),
            "入手能力一組解都沒砍掉（{} → {}），這個條件等於沒接上",
            without.candidates.len(),
            with.candidates.len()
        );
    }

    /// 入手能力對不上時要乾脆地回無解，而不是默默忽略。
    #[test]
    fn wrong_catch_stats_rule_everything_out() {
        let (grow, target, catch, _, _, opts) = wild_case();
        let bogus = Target::new(catch.lvl, 9999, 9999, 9999, 9999, 9999);
        let o = solve(
            grow,
            target,
            GuessOptions {
                catch: Some(bogus),
                ..opts
            },
        );
        assert!(
            o.candidates.is_empty(),
            "亂填的入手能力竟然還有 {} 組解",
            o.candidates.len()
        );
    }

    /// 入手能力比對的是**實際**檔次，不是圖鑑檔次 —— 掉過檔的寵也要推得出來。
    #[test]
    fn catch_stats_are_matched_against_the_actual_tier() {
        let catalog = GrowRange::new(30, 25, 18, 20, 22, DEFAULT_BPRATE);
        let actual = GrowRange::new(28, 25, 16, 20, 21, DEFAULT_BPRATE); // 體 −2 防 −2 魔 −1
        let random = [2, 2, 2, 2, 2];
        let manual = [5, 5, 3, 3, 3]; // 共 19 點 ＝ 30 - 1 - 10

        let now = stat_at(actual, 30, manual, random);
        let then = stat_at(actual, 11, [0; AXES], random);

        let o = solve(
            catalog,
            Target::new(30, now.hp, now.mp, now.atk, now.def, now.agi),
            GuessOptions {
                not_order_point: 10,
                random: RandomSearch::Exhaustive,
                catch: Some(Target::new(
                    11, then.hp, then.mp, then.atk, then.def, then.agi,
                )),
                ..Default::default()
            },
        );
        assert!(!o.candidates.is_empty(), "掉檔的野寵帶入手能力就推不出來了");
        assert!(
            o.candidates
                .iter()
                .any(|c| c.grow == actual && c.random == random),
            "解裡沒有實際檔次 {:?}",
            actual.to_array()
        );
    }

    /// 觀測值亂填時應該是無解，而不是 panic 或吐出垃圾。
    #[test]
    fn impossible_target_yields_no_candidates() {
        let grow = GrowRange::new(10, 10, 10, 10, 10, DEFAULT_BPRATE);
        let target = Target::new(5, 99999, 99999, 99999, 99999, 99999);
        let o = solve(grow, target, GuessOptions::default());
        assert!(o.candidates.is_empty());
    }
}
