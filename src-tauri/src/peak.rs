//! 峰谷计价:把按天成本按**真实发生的小时**拆成平价段与高峰段。
//!
//! DeepSeek 的高峰时段是北京时间周一至周五 09:00-12:00、14:00-18:00,高峰单价是
//! 平价的 2 倍。按天表没有小时信息,所以要从按小时表里取出每个
//! (date, hour, model, provider) 的四类 token 数,判出各自是否落在高峰,再聚合成
//! "该 (date, model, provider) 桶里每类 token 的高峰占比"。
//!
//! 两条设计约束:
//!
//! 1. **token 数仍以按天表为准**。本机实测按小时表与按天表差 8%(按小时表缺近期日),
//!    拿按小时表出总额会让日总额跳变。峰谷只改变**单价**,不改变 token 数。
//! 2. **时区换算在 Rust 里做,不在 SQL 里**。库里存的 (date, hour) 是**本地**时间,
//!    高峰定义是北京时间;直接拿本地 hour 判高峰在 UTC+8 本机碰巧等价,换个时区就错,
//!    跨日边界也会错。这里用 chrono 把"本地 date+hour"转成北京时间再判。

use std::collections::HashMap;

/// 每类 token 落在高峰时段的比例(0.0 = 全平价,1.0 = 全高峰)
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PeakShare {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

/// 四类 token 各自的累计量,顺序:输入 / 输出 / 缓存读 / 缓存写
type TokenAmounts = [f64; 4];

/// 一个桶里四类 token 各自的总量与高峰量。
///
/// 四类必须分开累计:以前每小时只有一个"四类合计"当权重,缓存读往往占九成以上,
/// 输出的占比就被缓存读的时段分布带着走 —— 平价时段的输出也会按高峰价算。
#[derive(Debug, Clone, Copy, Default)]
struct PeakTally {
    peak: TokenAmounts,
    total: TokenAmounts,
}

impl PeakTally {
    fn add(&mut self, on: bool, tokens: TokenAmounts) {
        for (i, amount) in tokens.into_iter().enumerate() {
            self.total[i] += amount;
            if on {
                self.peak[i] += amount;
            }
        }
    }

    /// 四类各自的高峰占比;某一类没有小时数据时取 `fallback` 里的同一类
    fn share(&self, fallback: PeakShare) -> PeakShare {
        let ratio = |i: usize, other: f64| {
            if self.total[i] > 0.0 {
                self.peak[i] / self.total[i]
            } else {
                other
            }
        };
        PeakShare {
            input: ratio(0, fallback.input),
            output: ratio(1, fallback.output),
            cache_read: ratio(2, fallback.cache_read),
            cache_write: ratio(3, fallback.cache_write),
        }
    }
}

/// 按 (date, model, provider) 索引的峰值占比表
#[derive(Debug, Default)]
pub struct PeakShares {
    by_bucket: HashMap<(String, String, String), PeakTally>,
    /// 兜底:某模型在整个查询区间里的整体占比(该桶没有小时数据时用)
    by_model: HashMap<String, PeakTally>,
}

impl PeakShares {
    /// 某桶的峰值占比。桶(或桶里某一类 token)没有小时数据 → 回退到该模型的区间整体占比;
    /// 该模型完全没有小时数据 → 全平价(p=0),与加峰谷之前逐位一致。
    pub fn get(&self, date: &str, model: &str, provider: &str) -> PeakShare {
        let fallback = self.model_share(model);
        match self
            .by_bucket
            .get(&(date.to_string(), model.to_string(), provider.to_string()))
        {
            Some(tally) => tally.share(fallback),
            None => fallback,
        }
    }

    /// 该模型在整个区间里的整体峰值占比(明细表按会话聚合、拿不到逐日桶时用)。
    /// 与逐桶取值同源同口径,只是分辨率粗一档。
    pub fn model_share(&self, model: &str) -> PeakShare {
        self.by_model
            .get(model)
            .map(|tally| tally.share(PeakShare::default()))
            .unwrap_or_default()
    }

    /// 并入一个小时的观测:on = 该小时是否高峰,tokens = 四类 token 各自的量
    pub fn add(&mut self, date: &str, model: &str, provider: &str, on: bool, tokens: TokenAmounts) {
        self.by_bucket
            .entry((date.to_string(), model.to_string(), provider.to_string()))
            .or_default()
            .add(on, tokens);
        self.by_model.entry(model.to_string()).or_default().add(on, tokens);
    }
}

/// 某个"本地 date + hour"是否落在 DeepSeek 高峰时段(北京时间,周一至周五)。
///
/// 节假日不建模:官方口径排除法定节假日,但影响 <1%,而且需要一张会过期的日历。
pub fn is_peak_hour(date: &str, hour: i64) -> bool {
    is_peak_hour_in(&chrono::Local, date, hour)
}

/// `local`:date 和 hour 是哪个时区的墙上时间
fn is_peak_hour_in(local: &impl chrono::TimeZone, date: &str, hour: i64) -> bool {
    use chrono::{Datelike, FixedOffset, NaiveDate, Timelike, Weekday};
    let Ok(naive) = NaiveDate::parse_from_str(date, "%Y-%m-%d") else {
        return false;
    };
    let Some(naive_time) = naive.and_hms_opt(hour.clamp(0, 23) as u32, 0, 0) else {
        return false;
    };
    // 库里是**本地**墙上时间:先按本地时区落到一个瞬时,再换算到北京时间。
    // 直接拼北京时间会在别的时区算错日期边界(跨日的小时会被归到错误的星期)。
    let Some(local) = naive_time.and_local_timezone(local.clone()).single() else {
        return false;
    };
    let beijing = local.with_timezone(&FixedOffset::east_opt(8 * 3600).unwrap());
    if matches!(beijing.weekday(), Weekday::Sat | Weekday::Sun) {
        return false;
    }
    let h = beijing.hour();
    (9..12).contains(&h) || (14..18).contains(&h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peak_hours_are_beijing_weekday_morning_and_afternoon() {
        // 2026-09-21 是周一
        let hours = |offset: i32, date: &str| -> Vec<i64> {
            (0..24)
                .filter(|h| is_peak_hour_in(&zone(offset), date, *h))
                .collect()
        };
        assert_eq!(hours(8, "2026-09-21"), [9, 10, 11, 14, 15, 16, 17]);
        assert_eq!(hours(9, "2026-09-21"), [10, 11, 12, 15, 16, 17, 18]);
        assert_eq!(hours(0, "2026-09-21"), [1, 2, 3, 6, 7, 8, 9]);
        // 纽约的周日晚上已经是北京周一上午
        assert_eq!(hours(-4, "2026-09-20"), [21, 22, 23]);
    }

    fn zone(hours: i32) -> chrono::FixedOffset {
        chrono::FixedOffset::east_opt(hours * 3600).unwrap()
    }

    #[test]
    fn weekends_have_no_peak() {
        // 2026-09-19 周六、09-20 周日
        for h in [9, 10, 14, 15] {
            assert!(!is_peak_hour_in(&zone(8), "2026-09-19", h));
            assert!(!is_peak_hour_in(&zone(8), "2026-09-20", h));
        }
    }

    #[test]
    fn malformed_dates_are_off_peak() {
        assert!(!is_peak_hour("", 10));
        assert!(!is_peak_hour("not-a-date", 10));
        assert!(!is_peak_hour_in(&zone(8), "2026-09-21", 99), "越界小时按 23 处理,不是高峰");
    }

    /// 加权合并:3/4 的量在高峰 → 占比 0.75
    #[test]
    fn shares_merge_weighted_by_token_volume() {
        let mut s = PeakShares::default();
        s.add("2026-09-21", "m", "p", true, [30.0; 4]);
        s.add("2026-09-21", "m", "p", false, [10.0; 4]);
        let got = s.get("2026-09-21", "m", "p");
        assert!((got.input - 0.75).abs() < 1e-9, "got {got:?}");
        assert!((got.output - 0.75).abs() < 1e-9);
    }

    /// 桶没有小时数据 → 回退到该模型的区间整体占比;模型完全没有 → 全平价
    #[test]
    fn missing_buckets_fall_back_then_to_zero() {
        let mut s = PeakShares::default();
        s.add("2026-09-21", "m", "p", true, [10.0; 4]);
        assert_eq!(
            s.get("2026-09-21", "m", "p").input,
            1.0,
            "有小时数据的桶按实际算"
        );
        assert_eq!(
            s.get("2026-09-20", "m", "p").input,
            1.0,
            "缺这个桶 → 回退到模型区间占比"
        );
        assert_eq!(
            s.get("2026-09-21", "other", "p").input,
            0.0,
            "模型完全没有小时数据 → 全平价"
        );
    }

    /// 同一个桶里既有高峰又有平价的多个小时:按各小时 token 量加权
    #[test]
    fn same_bucket_merges_across_hours() {
        let mut s = PeakShares::default();
        s.add("2026-09-21", "m", "p", true, [3.0; 4]);
        s.add("2026-09-21", "m", "p", false, [1.0; 4]);
        s.add("2026-09-21", "m", "p", true, [4.0; 4]);
        // 高峰 7 / 总 8
        let got = s.get("2026-09-21", "m", "p");
        assert!((got.input - 0.875).abs() < 1e-9, "got {got:?}");
    }

    /// 四类各自加权:输出全在平价时段,就不能被高峰时段的大量缓存读带高
    #[test]
    fn each_token_kind_is_weighted_by_its_own_volume() {
        let mut s = PeakShares::default();
        s.add("2026-09-21", "m", "p", true, [0.0, 0.0, 1000.0, 0.0]);
        s.add("2026-09-21", "m", "p", false, [30.0, 100.0, 0.0, 0.0]);
        s.add("2026-09-21", "m", "p", true, [10.0, 0.0, 0.0, 0.0]);
        for got in [s.get("2026-09-21", "m", "p"), s.model_share("m")] {
            assert_eq!(got.output, 0.0, "got {got:?}");
            assert_eq!(got.cache_read, 1.0);
            assert_eq!(got.input, 0.25);
            assert_eq!(got.cache_write, 0.0, "没有数据的那一类按平价");
        }
    }
}
