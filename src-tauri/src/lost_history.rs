//! 全量重建时,保住"日志已经被清掉"的那部分历史。
//!
//! Claude Code 默认清理约 30 天前的日志,用户也可能自己删。重建只能读到还在的日志,
//! 直接替换会让那些天的数字变小、会话整条消失,而且再也算不回来。规则(用户定的):
//! 日志已经不在的,保留旧数字和会话;日志都在的,以重算结果为准。
//!
//! 做法:用库里的游标找出"计过、但现在没了"的日志,按会话起止时间圈出受影响的日子。
//! 只在这些日子和会话上,把旧值里**不来自现存日志**的那部分加回重算结果:
//!
//! ```text
//! 结果 = 重算 + max(0, 旧值 − 现存日志在上次入库时的贡献)
//! ```
//!
//! 不用"新旧取较大":同一天既有丢失的日志、又有还没入库的新用量时,取较大会漏掉新用量,
//! 而游标已经推到末尾,再也补不回来。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::{params, Connection, Transaction};

use crate::error::Result;
use crate::model::{local_date, UsageRecord};
use crate::providers::{codex, FileCursor};
use crate::store::{write_records, SCHEMA, SQL_META_UPSERT};

/// 没有旧游标可依,整份读
const WHOLE: u64 = u64::MAX;

/// 日志会被外部清理、需要保住历史的三种格式。自定义 Agent 跟随它选的格式。
#[derive(Clone, Copy, PartialEq)]
pub enum LogFormat {
    ClaudeCode,
    Codex,
    Zcode,
}

/// 一份日志的用量记在哪些会话上
enum Owner {
    Known(Vec<String>),
    /// 旧版本留下的游标没记会话,只能按文件名约定推断
    Guess(String),
}

impl LogFormat {
    fn owner(self, path: &str, cursor: &FileCursor) -> Owner {
        let p = Path::new(path);
        let stem = |p: &Path| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string()
        };
        match self {
            LogFormat::ClaudeCode => {
                // <会话>.jsonl,或 <会话>/subagents/**/*.jsonl
                let session = p
                    .ancestors()
                    .find(|a| a.file_name().is_some_and(|n| n == "subagents"))
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .and_then(|n| n.to_str())
                    .map(str::to_string);
                Owner::Known(vec![session.unwrap_or_else(|| stem(p))])
            }
            LogFormat::Codex => match cursor.extra.get("session_id").and_then(|v| v.as_str()) {
                Some(id) => Owner::Known(vec![id.to_string()]),
                None => Owner::Guess(codex::thread_id_from_filename(p).unwrap_or_default()),
            },
            LogFormat::Zcode => {
                let recorded = cursor.extra.get("sessions");
                if let Some(list) =
                    recorded.and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
                {
                    return Owner::Known(list);
                }
                // model-io-<会话>.jsonl,或 agents/<会话>/<子代理>/transcript.jsonl
                let session = if stem(p) == "transcript" {
                    p.ancestors().nth(2).map(stem).unwrap_or_default()
                } else {
                    stem(p).trim_start_matches("model-io-").to_string()
                };
                Owner::Guess(session)
            }
        }
    }

    /// 旧日志 `path` 现在的下落:(是否算丢失, 还能从哪个文件读回它当时的贡献、读到哪)
    fn locate(
        self,
        path: &str,
        before: &HashMap<String, FileCursor>,
        current: &HashMap<String, FileCursor>,
    ) -> (bool, Option<(String, u64)>) {
        let offset = before.get(path).map_or(0, |c| c.offset);
        if current.contains_key(path) {
            return (false, Some((path.to_string(), offset)));
        }
        if self != LogFormat::Codex {
            return (true, None);
        }
        // Codex 每个 thread 只读最新的一份 rollout,旧的那份不在 current 里不等于丢了
        let old = Path::new(path);
        let thread = codex::thread_id_from_filename(old);
        let Some(now) = current
            .keys()
            .find(|k| thread.is_some() && codex::thread_id_from_filename(Path::new(k)) == thread)
        else {
            return (true, None);
        };
        let now_name = Path::new(now).file_name();
        if now_name == old.file_name() {
            return (false, Some((now.clone(), offset))); // 归档:同一个文件换了目录
        }
        // 续接出来的新文件重放了全部历史;反过来,只剩更旧的那份就是丢了后半段
        let lost = now_name < old.file_name();
        if !lost && old.is_file() {
            return (false, Some((path.to_string(), offset)));
        }
        // 自己也有游标就读到游标处;没有就整份读,新写的部分由 `counted_before` 剔掉
        let limit = before.get(now).map_or(WHOLE, |c| c.offset);
        (lost, Some((now.clone(), limit)))
    }
}

/// 一个会话已入库用量的起止(本地日期 + 最后一次活跃的毫秒时间戳)
pub struct Span {
    from: String,
    to: String,
    last_active: i64,
}

/// 这条重读出来的记录当时是否已经入库。续接出来的新文件没有旧游标可依,只能按时间
/// 划线:晚于该会话上次入库时刻的是新用量,算进"旧贡献"就会把它从结果里扣掉。
pub fn counted_before(record: &UsageRecord, spans: &HashMap<String, Span>) -> bool {
    match &record.session_id {
        Some(id) => spans.get(id).is_some_and(|s| record.ts <= s.last_active),
        None => true,
    }
}

/// 要保住的历史
pub struct LostHistory {
    /// 受影响的日期区间(含两端)
    ranges: Vec<(String, String)>,
    sessions: HashSet<String>,
    /// 有丢失的日志认不出属于哪个会话:宁可全部保留,也不猜
    everything: bool,
    /// 现存日志在上次入库时的贡献
    pub present: Vec<UsageRecord>,
}

pub struct Plan {
    /// 丢失日志的游标键。重建后要留着:下一次重建还得靠它们认出这些历史
    pub lost: Vec<String>,
    /// 为了算 `present` 要重读的文件 → 读到哪个字节
    pub upto: HashMap<String, u64>,
    /// 同样要重读、但没有旧游标的文件:整份读,再用 `counted_before` 按时间剔掉新用量
    pub unmarked: HashMap<String, u64>,
    pub history: LostHistory,
}

/// 对比重建前后的游标。None = 没有丢失任何计过用量的日志,重建照常整体替换。
/// `spans` 只含真正计过用量的会话。
pub fn plan(
    format: LogFormat,
    before: &HashMap<String, FileCursor>,
    current: &HashMap<String, FileCursor>,
    spans: &HashMap<String, Span>,
) -> Option<Plan> {
    let mut lost = Vec::new();
    let mut readable = Vec::new();
    let mut history = LostHistory {
        ranges: vec![],
        sessions: HashSet::new(),
        everything: false,
        present: vec![],
    };
    for (path, cursor) in before {
        let (is_lost, source) = format.locate(path, before, current);
        let owner = format.owner(path, cursor);
        if is_lost {
            let sessions = match &owner {
                Owner::Known(list) => list.clone(),
                Owner::Guess(id) => vec![id.clone()],
            };
            let counted: Vec<_> = sessions
                .into_iter()
                .filter_map(|s| {
                    spans
                        .get(&s)
                        .map(|span| (s, (span.from.clone(), span.to.clone())))
                })
                .collect();
            match (&owner, counted.is_empty()) {
                // 会话确定、库里却没有它:这份日志本来就没有用量,丢了也不影响什么
                (Owner::Known(_), true) => continue,
                (Owner::Guess(_), true) => history.everything = true,
                _ => {}
            }
            for (session, span) in counted {
                history.sessions.insert(session);
                history.ranges.push(span);
            }
            lost.push(path.clone());
        }
        if let Some(source) = source {
            readable.push((owner, source));
        }
    }
    if lost.is_empty() {
        return None;
    }
    if history.everything {
        history.ranges = vec![("0000-01-01".into(), "9999-12-31".into())];
    }
    // 只重读和受影响日子有交集的会话:丢的多半是最老的日志,其余的不必再读一遍
    let touches = |s: &String| {
        spans.get(s).is_some_and(|s| {
            history
                .ranges
                .iter()
                .any(|(a, b)| s.from <= *b && *a <= s.to)
        })
    };
    let mut upto: HashMap<String, u64> = HashMap::new();
    for (owner, (path, limit)) in readable {
        let needed = match &owner {
            Owner::Known(list) => list.iter().any(touches),
            Owner::Guess(_) => true,
        };
        if needed {
            let slot = upto.entry(path).or_default();
            *slot = (*slot).max(limit);
        }
    }
    let (unmarked, upto) = upto.into_iter().partition(|(_, limit)| *limit == WHOLE);
    Some(Plan {
        lost,
        upto,
        unmarked,
        history,
    })
}

struct Table {
    name: &'static str,
    keys: &'static [&'static str],
    sums: &'static [&'static str],
    /// 取较大而不是相加的列
    latest: Option<&'static str>,
}

const TOKENS: &[&str] = &[
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
    "calls",
    "cost",
];

/// 每张表的第一个键列是范围列:日期或会话
const TABLES: [Table; 4] = [
    Table {
        name: "usage_daily",
        keys: &["date", "model", "provider"],
        sums: TOKENS,
        latest: None,
    },
    Table {
        name: "usage_hourly",
        keys: &["date", "hour", "model", "provider"],
        sums: TOKENS,
        latest: None,
    },
    Table {
        name: "usage_speed",
        keys: &["date", "model", "provider"],
        sums: &[
            "gen_output",
            "gen_ms",
            "samples",
            "est_output",
            "est_ms",
            "est_samples",
            "ttft_ms",
            "ttft_samples",
        ],
        latest: None,
    },
    Table {
        name: "usage_session_models",
        keys: &["session_id", "model", "provider"],
        sums: TOKENS,
        latest: Some("last_ts"),
    },
];

type Rows = HashMap<Vec<String>, Vec<f64>>;

impl Table {
    fn columns(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.sums.iter().copied().chain(self.latest)
    }

    /// 键 → 各数值列(token 数远小于 2^53,用 f64 不丢精度)
    fn read(&self, conn: &Connection, agent: &str) -> Result<Rows> {
        let keys: Vec<String> = self
            .keys
            .iter()
            .map(|k| format!("CAST({k} AS TEXT)"))
            .collect();
        let values: Vec<&str> = self.columns().collect();
        let mut stmt = conn.prepare(&format!(
            "SELECT {}, {} FROM {} WHERE agent=?1",
            keys.join(","),
            values.join(","),
            self.name
        ))?;
        let rows = stmt.query_map(params![agent], |row| {
            let k = (0..keys.len())
                .map(|i| row.get(i))
                .collect::<rusqlite::Result<_>>()?;
            let v = (0..values.len())
                .map(|i| row.get(keys.len() + i))
                .collect::<rusqlite::Result<_>>()?;
            Ok((k, v))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn add(&self, tx: &Transaction, agent: &str, key: &[String], values: &[f64]) -> Result<()> {
        let columns: Vec<&str> = self.keys.iter().copied().chain(self.columns()).collect();
        let marks: Vec<String> = (2..columns.len() + 2).map(|i| format!("?{i}")).collect();
        let updates: Vec<String> = self
            .sums
            .iter()
            .map(|c| format!("{c}={c}+excluded.{c}"))
            .chain(self.latest.map(|c| format!("{c}=MAX({c},excluded.{c})")))
            .collect();
        let mut bound: Vec<&dyn rusqlite::ToSql> = vec![&agent];
        bound.extend(key.iter().map(|k| k as &dyn rusqlite::ToSql));
        bound.extend(values.iter().map(|v| v as &dyn rusqlite::ToSql));
        tx.execute(
            &format!(
                "INSERT INTO {} (agent,{}) VALUES (?1,{}) ON CONFLICT(agent,{}) DO UPDATE SET {}",
                self.name,
                columns.join(","),
                marks.join(","),
                self.keys.join(","),
                updates.join(",")
            ),
            bound.as_slice(),
        )?;
        Ok(())
    }
}

/// 要加回去的行:在清表**之前**算好,写完重算结果之后再加
pub(crate) struct Carry {
    /// 这些日期的旧行必须一并清掉,否则旧值会和加回的部分叠加
    pub dates: HashSet<String>,
    rows: Vec<(usize, Vec<String>, Vec<f64>)>,
    meta: Vec<(
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
    )>,
}

impl LostHistory {
    fn covers(&self, table: &Table, scope: &str) -> bool {
        if self.everything {
            return true;
        }
        if table.keys[0] == "session_id" {
            return self.sessions.contains(scope);
        }
        self.ranges
            .iter()
            .any(|(a, b)| a.as_str() <= scope && scope <= b.as_str())
    }

    pub(crate) fn collect(&self, tx: &Transaction, agent: &str) -> Result<Carry> {
        // 现存日志的贡献写进一个内存库,分桶规则就和正式入库完全一致
        let mut scratch = Connection::open_in_memory()?;
        scratch.execute_batch(SCHEMA)?;
        let stx = scratch.transaction()?;
        write_records(&stx, &self.present)?;

        let mut carry = Carry {
            dates: HashSet::new(),
            rows: vec![],
            meta: vec![],
        };
        for (i, table) in TABLES.iter().enumerate() {
            let present = table.read(&stx, agent)?;
            for (key, mut values) in table.read(tx, agent)? {
                if !self.covers(table, &key[0]) {
                    continue;
                }
                if table.keys[0] == "date" {
                    carry.dates.insert(key[0].clone());
                }
                let known = present.get(&key);
                for (j, v) in values.iter_mut().take(table.sums.len()).enumerate() {
                    *v = (*v - known.map_or(0.0, |k| k[j])).max(0.0);
                }
                // 费用相减会留下极小的浮点误差,不算有剩余
                if values[..table.sums.len()].iter().any(|v| *v > 1e-9) {
                    carry.rows.push((i, key, values));
                }
            }
        }
        let mut stmt = tx.prepare(
            "SELECT session_id, project, title, started_at, last_active
             FROM session_meta WHERE agent=?1",
        )?;
        let rows = stmt.query_map(params![agent], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
        for row in rows {
            let row: (String, _, _, _, _) = row?;
            if self.everything || self.sessions.contains(&row.0) {
                carry.meta.push(row);
            }
        }
        Ok(carry)
    }
}

impl Carry {
    pub(crate) fn restore(&self, tx: &Transaction, agent: &str) -> Result<()> {
        for (table, key, values) in &self.rows {
            TABLES[*table].add(tx, agent, key, values)?;
        }
        for (session, project, title, started, active) in &self.meta {
            tx.execute(
                SQL_META_UPSERT,
                params![agent, session, project, title, started, active],
            )?;
        }
        Ok(())
    }
}

/// 会话 → 已入库用量的起止
pub(crate) fn session_spans(conn: &Connection, agent: &str) -> Result<HashMap<String, Span>> {
    let mut stmt = conn
        .prepare("SELECT session_id, started_at, last_active FROM session_meta WHERE agent=?1")?;
    let rows = stmt.query_map(params![agent], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<i64>>(1)?.filter(|t| *t > 0),
            r.get::<_, Option<i64>>(2)?.unwrap_or(0),
        ))
    })?;
    let mut spans = HashMap::new();
    for row in rows {
        let (session, started, active) = row?;
        spans.insert(
            session,
            Span {
                from: local_date(started.unwrap_or(active)),
                to: local_date(active),
                last_active: active,
            },
        );
    }
    Ok(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::custom::CustomProvider;
    use crate::settings::CustomAgentConfig;
    use crate::store::Store;
    use crate::{scan_and_store, ScanMeta};
    use serde_json::{json, Value};
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    const AGENT: &str = "log";
    const DAY1: &str = "2026-08-30";
    const DAY2: &str = "2026-08-31";

    /// 一个指向临时目录的自定义 Agent + 空库,走和应用一样的 scan_and_store
    struct Bench {
        root: PathBuf,
        store: Store,
        meta: Mutex<ScanMeta>,
        provider: CustomProvider,
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    impl Bench {
        fn new(kind: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "otr-lost-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(root.join("logs")).unwrap();
            Self {
                store: Store::open(&root.join("t.db")).unwrap(),
                meta: Mutex::new(ScanMeta::default()),
                provider: CustomProvider::new(CustomAgentConfig {
                    id: AGENT.into(),
                    name: "Log".into(),
                    kind: kind.into(),
                    dir: root.join("logs").to_string_lossy().into_owned(),
                }),
                root,
            }
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.root.join("logs").join(rel)
        }

        fn append(&self, rel: &str, lines: &[Value]) {
            let path = self.path(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            for line in lines {
                writeln!(f, "{line}").unwrap();
            }
        }

        fn remove(&self, rel: &str) {
            fs::remove_file(self.path(rel)).unwrap();
        }

        /// 返回这次实际是否走了重建
        fn scan(&self, full: bool) -> bool {
            let (result, full) = scan_and_store(&self.store, &self.meta, &self.provider, full);
            result.unwrap();
            full
        }

        /// 应用重启:内存基线清空,只剩库里的
        fn restart(&self) {
            *crate::lock(&self.meta) = ScanMeta::default();
        }

        /// 直接往库里多记一笔,模拟旧版本留下的重复计
        fn inflate(&self, session: &str, ts: &str, input: u64) {
            let record = UsageRecord {
                agent: AGENT.into(),
                session_id: Some(session.into()),
                model: Some("m".into()),
                ts: ms(ts),
                input_tokens: input,
                calls: 1,
                ..Default::default()
            };
            self.store
                .apply_scan(AGENT, &[record], &[], &[], None)
                .unwrap();
        }

        fn sum(&self, table: &str, filter: &str) -> i64 {
            Connection::open(self.root.join("t.db"))
                .unwrap()
                .query_row(
                    &format!(
                        "SELECT COALESCE(SUM(input_tokens+output_tokens+cache_read_tokens
                         +cache_write_tokens),0) FROM {table} WHERE agent='{AGENT}' {filter}"
                    ),
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        }

        fn day(&self, date: &str) -> i64 {
            let filter = format!("AND date='{date}'");
            let daily = self.sum("usage_daily", &filter);
            assert_eq!(
                daily,
                self.sum("usage_hourly", &filter),
                "{date} 按天≠按小时"
            );
            daily
        }

        fn session(&self, id: &str) -> i64 {
            self.sum("usage_session_models", &format!("AND session_id='{id}'"))
        }

        /// 总数;同时要求按天、按小时、会话三处一致
        fn total(&self) -> i64 {
            let daily = self.sum("usage_daily", "");
            assert_eq!(daily, self.sum("usage_hourly", ""), "按天≠按小时");
            assert_eq!(daily, self.sum("usage_session_models", ""), "按天≠会话");
            daily
        }

        /// 速度表的输出 token 数(只含估得出耗时的调用)
        fn speed_output(&self) -> i64 {
            Connection::open(self.root.join("t.db"))
                .unwrap()
                .query_row(
                    "SELECT COALESCE(SUM(gen_output+est_output),0) FROM usage_speed",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        }
    }

    fn ms(ts: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(ts)
            .unwrap()
            .timestamp_millis()
    }

    fn at(day: &str, minute: u32) -> String {
        format!("{day}T06:{minute:02}:00Z")
    }

    // ---- Claude Code ----

    fn claude(id: &str, ts: &str, input: u64) -> Value {
        json!({"type": "assistant", "timestamp": ts, "requestId": id,
               "message": {"id": id, "model": "m", "usage": {"input_tokens": input}}})
    }

    /// 带用户行,能估出速度
    fn claude_timed(id: &str, day: &str, minute: u32, output: u64) -> [Value; 2] {
        [
            json!({"type": "user", "timestamp": format!("{day}T06:{minute:02}:00Z")}),
            json!({"type": "assistant", "timestamp": format!("{day}T06:{minute:02}:10Z"),
                   "requestId": id,
                   "message": {"id": id, "model": "m", "usage": {"output_tokens": output}}}),
        ]
    }

    #[test]
    fn claude_keeps_deleted_session_across_repeated_rebuilds() {
        let b = Bench::new("claude-code");
        b.append("p/s1.jsonl", &[claude("a", &at(DAY1, 1), 1000)]);
        b.append("p/s2.jsonl", &[claude("b", &at(DAY1, 2), 12)]);
        b.scan(false);
        b.remove("p/s1.jsonl");
        for _ in 0..3 {
            b.restart();
            b.scan(true);
            assert_eq!(b.total(), 1012);
            assert_eq!((b.session("s1"), b.session("s2")), (1000, 12));
        }
    }

    #[test]
    fn claude_adds_usage_not_yet_stored_on_the_same_day() {
        let b = Bench::new("claude-code");
        b.append("p/s1.jsonl", &[claude("a", &at(DAY1, 1), 1000)]);
        b.append("p/s2.jsonl", &[claude("b", &at(DAY1, 2), 12)]);
        b.scan(false);
        b.remove("p/s1.jsonl");
        // 重建前刚写下的一条,以及旧版本从没读过的子代理日志
        b.append("p/s2.jsonl", &[claude("c", &at(DAY1, 3), 50)]);
        b.append("p/s2/subagents/x.jsonl", &[claude("d", &at(DAY1, 4), 7)]);
        b.scan(true);
        assert_eq!(b.total(), 1069);
        assert_eq!(b.session("s2"), 69);
        b.scan(true);
        assert_eq!(b.total(), 1069);
    }

    #[test]
    fn claude_speed_follows_the_same_rule() {
        let b = Bench::new("claude-code");
        b.append("p/s1.jsonl", &claude_timed("a", DAY1, 1, 1000));
        b.append("p/s2.jsonl", &claude_timed("b", DAY1, 5, 200));
        b.scan(false);
        assert_eq!(b.speed_output(), 1200);
        b.remove("p/s1.jsonl");
        b.append("p/s2.jsonl", &claude_timed("c", DAY1, 9, 300));
        b.scan(true);
        b.scan(true);
        assert_eq!(b.speed_output(), 1500);
        assert_eq!(b.total(), 1500);
    }

    #[test]
    fn unaffected_days_are_corrected_even_when_another_day_lost_logs() {
        let b = Bench::new("claude-code");
        b.append("p/s1.jsonl", &[claude("a", &at(DAY1, 1), 1000)]);
        b.append("p/s2.jsonl", &[claude("b", &at(DAY2, 2), 12)]);
        b.scan(false);
        b.inflate("s2", &at(DAY2, 2), 12);
        b.remove("p/s1.jsonl");
        b.scan(true);
        assert_eq!((b.day(DAY1), b.day(DAY2)), (1000, 12));
        assert_eq!(b.total(), 1012);
    }

    #[test]
    fn unreadable_log_directory_loses_nothing_and_recovers_without_double_count() {
        let b = Bench::new("claude-code");
        b.append("p/s1.jsonl", &[claude("a", &at(DAY1, 1), 1000)]);
        b.scan(false);
        fs::rename(b.path("p"), b.root.join("away")).unwrap();
        b.scan(true);
        assert_eq!(b.total(), 1000);
        fs::rename(b.root.join("away"), b.path("p")).unwrap();
        b.append("p/s1.jsonl", &[claude("b", &at(DAY1, 2), 5)]);
        b.scan(false);
        assert_eq!(b.total(), 1005);
        b.scan(true);
        assert_eq!(b.total(), 1005);
    }

    /// 被删会话里的消息在另一个会话里还有一份副本。副本晚于那个会话上次活跃的时间,
    /// 但它在旧游标之内,必须算作现存日志的贡献,否则这一天会把它算两遍
    #[test]
    fn claude_copy_kept_in_another_session_is_not_counted_twice() {
        let b = Bench::new("claude-code");
        let copied = claude("a", &at(DAY1, 5), 100);
        b.append("p/s1.jsonl", &[copied.clone(), claude("x", &at(DAY1, 6), 1000)]);
        b.scan(false);
        b.append("p/s2.jsonl", &[claude("b", &at(DAY1, 1), 12), copied]);
        b.scan(false);
        assert_eq!((b.day(DAY1), b.session("s2")), (1112, 12));
        b.remove("p/s1.jsonl");
        for _ in 0..2 {
            b.scan(true);
            assert_eq!(b.day(DAY1), 1112);
        }
    }

    // ---- Codex ----

    fn rollout(day: &str, hour: u32, thread: u32) -> String {
        format!("rollout-{day}T{hour:02}-00-00-00000000-0000-0000-0000-{thread:012}.jsonl")
    }

    fn codex_head(session: &str) -> [Value; 2] {
        [
            json!({"timestamp": at(DAY1, 0), "type": "session_meta",
                   "payload": {"id": session, "cwd": "/w"}}),
            json!({"timestamp": at(DAY1, 0), "type": "turn_context", "payload": {"model": "m"}}),
        ]
    }

    fn codex_use(ts: &str, input: u64) -> Value {
        json!({"timestamp": ts, "type": "event_msg", "payload": {"type": "token_count",
               "info": {"last_token_usage": {"input_tokens": input, "output_tokens": 0}}}})
    }

    #[test]
    fn codex_keeps_deleted_rollout_when_resume_triggers_rebuild() {
        let b = Bench::new("codex");
        let (gone, old, new) = (
            rollout(DAY1, 1, 1),
            rollout(DAY1, 2, 2),
            rollout(DAY1, 3, 2),
        );
        b.append(&gone, &codex_head("t1"));
        b.append(&gone, &[codex_use(&at(DAY1, 1), 1002)]);
        b.append(&old, &codex_head("t2"));
        b.append(&old, &[codex_use(&at(DAY1, 2), 500)]);
        b.scan(false);
        assert_eq!(b.total(), 1502);

        b.remove(&gone);
        b.append(&new, &codex_head("t2"));
        b.append(
            &new,
            &[codex_use(&at(DAY1, 2), 500), codex_use(&at(DAY1, 9), 1)],
        );
        assert!(b.scan(false), "续接应自动转为重建");
        assert_eq!(b.total(), 1503);
        assert_eq!((b.session("t1"), b.session("t2")), (1002, 501));
        b.restart();
        b.scan(true);
        assert_eq!(b.total(), 1503);
    }

    /// 同上,但续接后旧文件也没了:新文件里那条新用量不能被当成旧贡献扣掉
    #[test]
    fn codex_resume_that_replaced_the_old_file_is_not_a_loss() {
        let b = Bench::new("codex");
        let (gone, old, new) = (
            rollout(DAY1, 1, 1),
            rollout(DAY1, 2, 2),
            rollout(DAY1, 3, 2),
        );
        b.append(&gone, &codex_head("t1"));
        b.append(&gone, &[codex_use(&at(DAY1, 1), 1002)]);
        b.append(&old, &codex_head("t2"));
        b.append(&old, &[codex_use(&at(DAY1, 2), 500)]);
        b.scan(false);
        b.remove(&gone);
        b.remove(&old);
        b.append(&new, &codex_head("t2"));
        b.append(
            &new,
            &[codex_use(&at(DAY1, 2), 500), codex_use(&at(DAY1, 9), 1)],
        );
        b.scan(true);
        assert_eq!(b.total(), 1503);
        b.scan(true);
        assert_eq!(b.total(), 1503);
    }

    #[test]
    fn codex_archived_or_fully_present_logs_are_recomputed() {
        let b = Bench::new("codex");
        let file = rollout(DAY1, 1, 1);
        b.append(&format!("sessions/{file}"), &codex_head("t1"));
        b.append(&format!("sessions/{file}"), &[codex_use(&at(DAY1, 1), 100)]);
        b.scan(false);
        b.inflate("t1", &at(DAY1, 1), 100);
        fs::create_dir_all(b.path("archived")).unwrap();
        fs::rename(
            b.path(&format!("sessions/{file}")),
            b.path(&format!("archived/{file}")),
        )
        .unwrap();
        b.scan(true);
        assert_eq!(b.total(), 100);
    }

    #[test]
    fn codex_keeps_history_when_only_the_older_copy_is_left() {
        let b = Bench::new("codex");
        let (old, new) = (rollout(DAY1, 1, 1), rollout(DAY1, 2, 1));
        for f in [&old, &new] {
            b.append(f, &codex_head("t1"));
            b.append(f, &[codex_use(&at(DAY1, 1), 100)]);
        }
        b.append(&new, &[codex_use(&at(DAY1, 5), 40)]);
        b.scan(false);
        assert_eq!(b.total(), 140);
        b.remove(&new);
        for _ in 0..2 {
            b.scan(true);
            assert_eq!(b.total(), 140);
        }
    }

    // ---- ZCode ----

    fn zcode(session: &str, id: &str, ts: &str, input: u64) -> Value {
        json!({"completedAt": ts, "startedAt": ts, "requestId": id, "sessionId": session,
               "model": {"modelId": "m"},
               "response": {"modelId": "m", "usage": {"inputTokens": input, "outputTokens": 0,
                            "cacheReadTokens": 0, "cacheWriteTokens": 0}}})
    }

    #[test]
    fn zcode_corrects_when_logs_exist_and_keeps_when_they_do_not() {
        let b = Bench::new("zcode");
        b.append("model-io-z1.jsonl", &[zcode("z1", "a", &at(DAY1, 1), 1000)]);
        b.append("model-io-z2.jsonl", &[zcode("z2", "b", &at(DAY2, 1), 12)]);
        b.scan(false);
        b.inflate("z2", &at(DAY2, 1), 12);
        b.scan(true);
        assert_eq!(b.total(), 1012, "日志都在:重复计要降下来");

        b.remove("model-io-z1.jsonl");
        b.append("model-io-z2.jsonl", &[zcode("z2", "c", &at(DAY2, 2), 5)]);
        for _ in 0..2 {
            b.scan(true);
            assert_eq!(b.total(), 1017);
            assert_eq!(b.session("z1"), 1000);
        }
    }

    /// 旧游标没记会话、文件名也对不上:不知道丢的是谁,就一个数字都不减
    #[test]
    fn zcode_keeps_everything_when_the_lost_log_cannot_be_identified() {
        let b = Bench::new("zcode");
        b.append("odd-name.jsonl", &[zcode("z1", "a", &at(DAY1, 1), 1000)]);
        b.append("model-io-z2.jsonl", &[zcode("z2", "b", &at(DAY2, 1), 12)]);
        b.scan(false);
        for cursor in crate::lock(&b.meta)
            .cursors
            .get_mut(AGENT)
            .unwrap()
            .values_mut()
        {
            cursor.extra.as_object_mut().unwrap().remove("sessions");
        }
        b.remove("odd-name.jsonl");
        b.scan(true);
        b.scan(true);
        assert_eq!(b.total(), 1012);
        assert_eq!(b.session("z1"), 1000);
    }
}
