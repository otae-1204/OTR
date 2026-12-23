use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::Result;
use crate::lost_history::LogFormat;
use crate::model::{iso_to_ms, now_ms, plausible_gen_ms, UsageRecord};
use crate::paths;
use crate::providers::jsonl_util::{self, u64f};
use crate::providers::{AgentProvider, ScanCtx};

pub struct CodexProvider;

const AGENT: &str = "codex";
/// v3: 累计值没动时不再把重复的 last_token_usage 再记一笔。
/// v4: 用回合起点到 token_count 的整段时间记估算速度（含首字等待）。
/// v5: 归档沿用旧游标、续接不再重复计;重建一次以纠正已经入库的重复。
pub const PARSER_VERSION: u64 = 5;

impl AgentProvider for CodexProvider {
    fn id(&self) -> &str {
        AGENT
    }

    fn display_name(&self) -> &str {
        "Codex CLI"
    }

    fn detect(&self) -> bool {
        paths::codex_sessions().is_dir()
    }

    fn watch_paths(&self) -> Vec<PathBuf> {
        vec![paths::codex_sessions(), paths::codex_archived_sessions()]
    }

    fn parser_version(&self) -> u64 {
        PARSER_VERSION
    }

    fn log_format(&self) -> Option<LogFormat> {
        Some(LogFormat::Codex)
    }

    fn scan(&self, ctx: &mut ScanCtx) -> Result<Vec<UsageRecord>> {
        scan_roots(
            &[paths::codex_sessions(), paths::codex_archived_sessions()],
            AGENT,
            ctx,
        )
    }
}

/// 扫描 "sessions/YYYY/MM/DD/rollout-*.jsonl" 布局的目录(自定义 Agent 可复用)
pub fn scan_roots(roots: &[PathBuf], agent: &str, ctx: &mut ScanCtx) -> Result<Vec<UsageRecord>> {
    let mut files = Vec::new();
    for root in roots {
        jsonl_util::collect_jsonl(root, 4, &mut files);
    }
    // codex resume 会在新 rollout 文件里重放整个会话历史,同一 thread 的旧副本
    // 若一起统计就会双计(CC-Switch 同款处理):按文件名尾部的 thread uuid 分组,
    // 每组只保留文件名最新(时间戳即字典序最大)的一份。
    // 先比文件名、再比路径:直接比完整路径时 sessions/ 恒大于 archived_sessions/,
    // 续接出来的新文件一归档,就会改选留在 sessions/ 里的旧副本。
    let mut groups: std::collections::HashMap<String, PathBuf> = std::collections::HashMap::new();
    for f in files {
        match thread_id_from_filename(&f) {
            Some(tid) => {
                let e = groups.entry(tid).or_insert_with(|| f.clone());
                if (f.file_name(), &f) > (e.file_name(), &*e) {
                    *e = f;
                }
            }
            // 文件名不符合 rollout 命名规则的,原样保留单独处理
            None => {
                groups.insert(f.to_string_lossy().to_string(), f);
            }
        }
    }
    let selected: Vec<PathBuf> = match ctx.upto {
        None => groups.into_values().collect(),
        // 点名要读的就是当时计过的那几份,不再按 thread 挑最新
        Some(limits) => limits.keys().map(PathBuf::from).collect(),
    };
    let mut records = Vec::new();
    // 派生会话整轮只汇总成一行日志:以前是每个文件打一条,一次全量扫描能刷几十行
    let mut derived = 0usize;
    let mut derived_parents: std::collections::HashSet<String> = std::collections::HashSet::new();
    for file in selected {
        // 子代理/派生会话(session_meta 带 parent_thread_id)的 rollout 会重放
        // 父线程的全部 token_count 历史,官方 /status 与 CC-Switch 均不计入,跳过。
        // 有游标说明以前已判定过不是派生会话,而 session_meta 是第一行、写下后不再变,
        // 不必每轮都把历史文件打开一遍。全量重建时游标是空的,照常逐个判定。
        if !ctx.cursors.contains_key(file.to_string_lossy().as_ref()) {
            if let Some((_, Some(parent))) = session_meta_thread_info(&file) {
                derived += 1;
                derived_parents.insert(parent);
                continue;
            }
        }
        if !adopt_thread_cursor(&file, ctx) {
            // resume 换了新文件:里面重放了旧文件已入库的历史,无法精确扣减 → 整 Agent 重建
            ctx.force_full = true;
            return Ok(vec![]);
        }
        if let Err(e) = scan_file(&file, agent, ctx, &mut records) {
            eprintln!("[{}] {}: {}", agent, file.display(), e);
        }
    }
    if derived > 0 {
        eprintln!(
            "[{}] 跳过 {} 个派生会话(来自 {} 个父线程):它们的 rollout 重放了父线程的完整 token_count 历史",
            agent,
            derived,
            derived_parents.len()
        );
    }
    Ok(records)
}

/// 选中的 rollout 还没有游标时,看同一 thread 是不是已经从别的文件统计过。
/// 返回 false = 换成了另一份 rollout(resume 重放),调用方必须要求全量重建。
///
/// 游标按路径存,而 codex 归档只是把同一个文件搬到 archived_sessions/:
/// 不把旧游标接过来就会从头再读一遍,整个会话双计。
/// 全量重建时游标是空的,这里恒返回 true,不会反复触发重建。
fn adopt_thread_cursor(file: &Path, ctx: &mut ScanCtx) -> bool {
    let key = file.to_string_lossy().to_string();
    if ctx.cursors.contains_key(&key) {
        return true;
    }
    let Some(thread) = thread_id_from_filename(file) else {
        return true;
    };
    let known: Vec<String> = ctx
        .cursors
        .keys()
        .filter(|k| k.contains(&thread))
        .filter(|k| thread_id_from_filename(Path::new(k)).as_deref() == Some(thread.as_str()))
        .cloned()
        .collect();
    if known.is_empty() {
        return true;
    }
    let same_file = known
        .iter()
        .find(|k| Path::new(k).file_name() == file.file_name());
    match same_file.and_then(|old| ctx.cursors.remove(old)) {
        Some(cursor) => {
            ctx.cursors.insert(key, cursor);
            true
        }
        None => false,
    }
}

/// usage 对象的 5 个计数:(input, cached, output, cacheWrite, reasoning)。
/// last_token_usage 与 total_token_usage 的字段名一致,可以共用一套读取。
type UsageParts = (u64, u64, u64, u64, u64);

fn usage_parts(v: &Value) -> UsageParts {
    (
        u64f(v, "input_tokens"),
        u64f(v, "cached_input_tokens"),
        u64f(v, "output_tokens"),
        u64f(v, "cache_write_input_tokens"),
        u64f(v, "reasoning_output_tokens"),
    )
}

fn parts_sum(p: UsageParts) -> u64 {
    p.0 + p.1 + p.2 + p.3 + p.4
}

fn parts_delta(cur: UsageParts, prev: UsageParts) -> UsageParts {
    (
        cur.0.saturating_sub(prev.0),
        cur.1.saturating_sub(prev.1),
        cur.2.saturating_sub(prev.2),
        cur.3.saturating_sub(prev.3),
        cur.4.saturating_sub(prev.4),
    )
}

/// 累计基准只增不减:累计值万一回退(会话重置),宁可饱和成 0 也不要下次再多算一遍
fn parts_max(a: UsageParts, b: UsageParts) -> UsageParts {
    (
        a.0.max(b.0),
        a.1.max(b.1),
        a.2.max(b.2),
        a.3.max(b.3),
        a.4.max(b.4),
    )
}

/// 读 session_meta(文件头部),返回 (自身 thread_id, parent_thread_id)
fn session_meta_thread_info(path: &Path) -> Option<(Option<String>, Option<String>)> {
    use std::fs::File;
    use std::io::{BufRead, BufReader};
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let Ok(line) = line else { continue };
        if !line.contains("\"session_meta\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let payload = v.get("payload").unwrap_or(&Value::Null);
        let thread_id = payload
            .get("id")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        let parent = payload
            .get("parent_thread_id")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        return Some((thread_id, parent));
    }
    None
}

/// rollout-<时间戳>-<uuid>.jsonl → uuid(末 5 段);与 CC-Switch 的 thread_id 提取一致
pub(crate) fn thread_id_from_filename(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let stem = stem.strip_prefix("rollout-")?;
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() < 5 {
        return None;
    }
    Some(parts[parts.len() - 5..].join("-"))
}

/// 逐事件解析:token_count 事件里的 `last_token_usage` 是该次请求的真实用量,
/// `total_token_usage` 是会话累计(且其 input_tokens 已包含 cached,不能当未缓存输入用,
/// 也不能拿累计差做日切分——跨天会话会把全部历史记到最后活跃日)。
/// 每个事件产出一条增量记录,时间取事件时间戳,按天分布即精确。
fn scan_file(
    path: &PathBuf,
    agent: &str,
    ctx: &mut ScanCtx,
    out: &mut Vec<UsageRecord>,
) -> Result<()> {
    let key = path.to_string_lossy().to_string();
    let Some(limit) = ctx.read_limit(&key) else {
        return Ok(());
    };
    let mut cursor = ctx.cursors.get(&key).cloned().unwrap_or_default();
    let Some(update) = jsonl_util::read_range(path, cursor.offset, limit)? else {
        return Ok(());
    };
    if update.truncated {
        // rollout 被截断/重写(轮转、compaction、清理):增量不可信,
        // 已入库的贡献无法精确扣减 → 让编排层整 Agent 重建
        ctx.force_full = true;
        return Ok(());
    }

    let mut session_id = cursor_string(&cursor, "session_id");
    let mut project = cursor_string(&cursor, "project");
    let mut model = cursor_string(&cursor, "model");
    // total_token_usage 的上一次读数:last_token_usage 缺失/归零时用它算增量兜底。
    // 以前这里存的是 "calls"(写出去之后从来没有任何地方读它)——已删掉换成真正有用的东西。
    let mut prev_total: UsageParts = cursor
        .extra
        .get("total")
        .and_then(|v| serde_json::from_value::<[u64; 5]>(v.clone()).ok())
        .map(|a| (a[0], a[1], a[2], a[3], a[4]))
        .unwrap_or_default();
    let mut last_ts: i64 = cursor.extra.get("ts").and_then(|v| v.as_i64()).unwrap_or(0);
    // 估算速度的起点：turn_context，或上一次已计入的 token_count。
    let mut speed_anchor: i64 = cursor
        .extra
        .get("speedAnchor")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    if cursor.offset > 0 && (session_id.is_none() || project.is_none() || model.is_none()) {
        recover_context(
            path,
            cursor.offset,
            &mut session_id,
            &mut project,
            &mut model,
        );
    }

    for line in &update.lines {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let top_type = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let payload = v.get("payload").cloned().unwrap_or(Value::Null);
        let ptype = payload
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or(top_type);
        update_model(&payload, &mut model);

        match ptype {
            "session_meta" => {
                if session_id.is_none() {
                    session_id = payload
                        .get("session_id")
                        .or_else(|| payload.get("id"))
                        .and_then(|x| x.as_str())
                        .map(|s| s.to_string());
                }
                if project.is_none() {
                    project = payload
                        .get("cwd")
                        .and_then(|x| x.as_str())
                        .map(|s| s.to_string());
                }
                if let Some(ts) = payload.get("timestamp").and_then(|x| x.as_str()) {
                    if let Some(ms) = iso_to_ms(ts) {
                        if last_ts == 0 {
                            last_ts = ms;
                        }
                    }
                }
            }
            "turn_context" => {
                if let Some(ms) = v.get("timestamp").and_then(|x| x.as_str()).and_then(iso_to_ms) {
                    speed_anchor = ms;
                }
            }
            "token_count" => {
                let info = payload.get("info").unwrap_or(&payload);
                let last = info.get("last_token_usage").filter(|v| v.is_object());
                let total = info.get("total_token_usage").filter(|v| v.is_object());
                if last.is_none() && total.is_none() {
                    // 会话结束时 codex 会补一个 info 为空的 token_count 事件,跳过
                    continue;
                }
                let last_parts = last.map(usage_parts).unwrap_or_default();
                let total_parts = total.map(usage_parts).unwrap_or_default();

                // ccusage 只在累计值前进时才采用 last。限流重发会把同一份
                // last 和同一份 total 再写一遍;累计没动却再记 last,就是重计。
                if total.is_some() && parts_sum(prev_total) > 0 && total_parts == prev_total {
                    continue;
                }

                // 优先用 last:它是这次请求的真实用量。
                // 但 last 偶尔缺失/归零而 total 还在涨,那一次调用就会无声消失 ——
                // 这时用累计值的增量兜底(ARCHITECTURE §5.3 的"取末次累计或用 last 累加")。
                // 兜底要求先有累计基准,否则第一个只有 total 的事件会把历史全部重算一遍。
                let parts = if parts_sum(last_parts) > 0 {
                    last_parts
                } else if parts_sum(prev_total) > 0 && parts_sum(total_parts) > 0 {
                    parts_delta(total_parts, prev_total)
                } else {
                    if total.is_some() {
                        prev_total = parts_max(prev_total, total_parts);
                    }
                    continue;
                };
                // 无论走哪条路都推进累计基准,避免下次 last 缺失时重复计算已经计过的部分
                if total.is_some() {
                    prev_total = parts_max(prev_total, total_parts);
                }

                let (in_total, cached, output, cache_write, reasoning) = parts;
                let event_ts = v.get("timestamp").and_then(|x| x.as_str()).and_then(iso_to_ms);
                let (est_output, est_ms, est_samples) = event_ts
                    .filter(|_| output > 0 && speed_anchor > 0)
                    .and_then(|end| plausible_gen_ms(end.saturating_sub(speed_anchor)))
                    .map(|ms| (output, ms, 1))
                    .unwrap_or((0, 0, 0));
                if let Some(end) = event_ts {
                    speed_anchor = end;
                }
                let r = UsageRecord {
                    agent: agent.into(),
                    session_id: session_id.clone(),
                    project: project.clone(),
                    model: model.clone(),
                    ts: event_ts.unwrap_or_else(now_ms),
                    est_output,
                    est_ms,
                    est_samples,
                    // input_tokens 两种口径都含 cached,统一减掉才是"未命中缓存的输入"
                    input_tokens: in_total.saturating_sub(cached),
                    output_tokens: output,
                    cache_read_tokens: cached,
                    cache_write_tokens: cache_write,
                    reasoning_tokens: reasoning,
                    calls: 1,
                    ..Default::default()
                };
                if r.total_tokens() > 0 {
                    out.push(r);
                }
            }
            _ => {}
        }
    }

    cursor.offset = update.new_offset;
    cursor.size = update.size;
    cursor.mtime_ms = jsonl_util::file_mtime_ms(path);
    cursor.extra = serde_json::json!({
        "version": PARSER_VERSION,
        "total": [prev_total.0, prev_total.1, prev_total.2, prev_total.3, prev_total.4],
        "ts": last_ts,
        "speedAnchor": speed_anchor,
        "session_id": session_id,
        "project": project,
        "model": model,
    });
    ctx.cursors.insert(key, cursor);
    Ok(())
}

fn cursor_string(cursor: &crate::providers::FileCursor, key: &str) -> Option<String> {
    cursor
        .extra
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn update_model(payload: &Value, model: &mut Option<String>) {
    if let Some(value) = payload.get("model").and_then(|value| value.as_str()) {
        if !value.is_empty() {
            *model = Some(value.to_owned());
        }
    }
}

fn recover_context(
    path: &Path,
    offset: u64,
    session_id: &mut Option<String>,
    project: &mut Option<String>,
    model: &mut Option<String>,
) {
    let Ok(file) = File::open(path) else {
        return;
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut read = 0u64;
    while reader
        .read_until(b'\n', &mut line)
        .ok()
        .filter(|size| *size > 0)
        .is_some()
    {
        let line_size = line.len() as u64;
        if read.saturating_add(line_size) > offset {
            break;
        }
        read = read.saturating_add(line_size);
        let text = String::from_utf8_lossy(&line);
        let Ok(value) = serde_json::from_str::<Value>(text.trim()) else {
            line.clear();
            continue;
        };
        let top_type = value
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let payload = value.get("payload").cloned().unwrap_or(Value::Null);
        let payload_type = payload
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or(top_type);
        if payload_type == "session_meta" {
            if session_id.is_none() {
                *session_id = payload
                    .get("session_id")
                    .or_else(|| payload.get("id"))
                    .and_then(|value| value.as_str())
                    .map(ToOwned::to_owned);
            }
            if project.is_none() {
                *project = payload
                    .get("cwd")
                    .and_then(|value| value.as_str())
                    .map(ToOwned::to_owned);
            }
        }
        update_model(&payload, model);
        line.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::scan_roots;
    use crate::providers::{FileCursor, ScanCtx};
    use std::collections::HashMap;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture_root() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("otr-codex-{}-{suffix}-{n}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    /// 只写 session_meta + turn_context,方便拼自定义的事件序列
    fn write_header(file: &mut std::fs::File, model: &str) {
        write_event(
            file,
            serde_json::json!({
                "timestamp": "2026-08-31T07:53:18.000Z",
                "type": "session_meta",
                "payload": {
                    "type": "session_meta",
                    "id": "session-1",
                    "cwd": r"C:\Code\Token-Show"
                }
            }),
        );
        write_event(
            file,
            serde_json::json!({
                "timestamp": "2026-08-31T07:53:19.000Z",
                "type": "response_item",
                "payload": {"type": "turn_context", "model": model}
            }),
        );
    }

    fn write_fixture(file: &mut std::fs::File, model: &str, input: u64) {
        write_header(file, model);
        write_token_count(file, "2026-08-31T07:53:20.000Z", input, 1);
    }

    /// 同时带 last 与 total 的事件(真实 codex 的 info 里两者都有)
    fn write_token_count_full(
        file: &mut std::fs::File,
        timestamp: &str,
        last: (u64, u64),
        total: (u64, u64),
    ) {
        write_event(
            file,
            serde_json::json!({
                "timestamp": timestamp,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "last_token_usage": {
                            "input_tokens": last.0,
                            "cached_input_tokens": 0,
                            "output_tokens": last.1
                        },
                        "total_token_usage": {
                            "input_tokens": total.0,
                            "cached_input_tokens": 0,
                            "output_tokens": total.1
                        }
                    }
                }
            }),
        );
    }

    fn write_event(file: &mut std::fs::File, value: serde_json::Value) {
        writeln!(file, "{value}").unwrap();
    }

    fn write_token_count(file: &mut std::fs::File, timestamp: &str, input: u64, output: u64) {
        write_event(
            file,
            serde_json::json!({
                "timestamp": timestamp,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "last_token_usage": {
                            "input_tokens": input,
                            "cached_input_tokens": 0,
                            "output_tokens": output
                        }
                    }
                }
            }),
        );
    }

    fn scan(
        root: &PathBuf,
        cursors: &mut HashMap<String, FileCursor>,
        full: bool,
    ) -> Vec<crate::model::UsageRecord> {
        let mut state = serde_json::Value::Null;
        let mut ctx = ScanCtx {
            full,
            force_full: false,
            upto: None,
            cursors,
            state: &mut state,
        };
        scan_roots(std::slice::from_ref(root), "codex", &mut ctx).unwrap()
    }

    #[test]
    fn incremental_scan_restores_model_from_cursor() {
        let root = fixture_root();
        let path =
            root.join("rollout-2026-08-31T07-53-17-11111111-2222-3333-4444-555555555555.jsonl");
        let mut file = fs::File::create(&path).unwrap();
        write_fixture(&mut file, "gpt-5.6-sol", 10);
        let mut cursors = HashMap::new();
        let first = scan(&root, &mut cursors, true);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(first[0].session_id.as_deref(), Some("session-1"));
        assert_eq!(first[0].project.as_deref(), Some(r"C:\Code\Token-Show"));

        write_token_count(&mut file, "2026-08-31T07:53:21.000Z", 20, 2);
        file.flush().unwrap();
        let second = scan(&root, &mut cursors, false);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(second[0].session_id.as_deref(), Some("session-1"));
        assert_eq!(second[0].project.as_deref(), Some(r"C:\Code\Token-Show"));
        assert_eq!(
            cursors.values().next().unwrap().extra["model"],
            "gpt-5.6-sol"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_cursor_recovers_context_from_file_prefix() {
        let root = fixture_root();
        let path =
            root.join("rollout-2026-08-31T07-53-17-11111111-2222-3333-4444-555555555555.jsonl");
        let mut file = fs::File::create(&path).unwrap();
        write_fixture(&mut file, "gpt-5.6-sol", 10);
        let offset = file.metadata().unwrap().len();
        write_token_count(&mut file, "2026-08-31T07:53:21.000Z", 20, 2);
        file.flush().unwrap();
        let mut cursors = HashMap::from([(
            path.to_string_lossy().to_string(),
            FileCursor {
                offset,
                size: offset,
                ..Default::default()
            },
        )]);
        let records = scan(&root, &mut cursors, false);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(records[0].session_id.as_deref(), Some("session-1"));
        assert_eq!(records[0].project.as_deref(), Some(r"C:\Code\Token-Show"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incremental_scan_tracks_model_switches() {
        let root = fixture_root();
        let path =
            root.join("rollout-2026-08-31T07-53-17-11111111-2222-3333-4444-555555555555.jsonl");
        let mut file = fs::File::create(&path).unwrap();
        write_fixture(&mut file, "gpt-5.6-sol", 10);
        let mut cursors = HashMap::new();
        let first = scan(&root, &mut cursors, true);
        assert_eq!(first[0].model.as_deref(), Some("gpt-5.6-sol"));
        write_event(
            &mut file,
            serde_json::json!({
                "timestamp": "2026-08-31T07:53:21.000Z",
                "type": "response_item",
                "payload": {"type": "turn_context", "model": "gpt-5.6-terra"}
            }),
        );
        write_token_count(&mut file, "2026-08-31T07:53:22.000Z", 30, 3);
        file.flush().unwrap();
        let second = scan(&root, &mut cursors, false);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].model.as_deref(), Some("gpt-5.6-terra"));
        fs::remove_dir_all(root).unwrap();
    }

    /// last_token_usage 缺失/归零时,必须用 total_token_usage 的增量兜底,
    /// 否则那一次调用会无声消失;同时又不能把已经计过的历史重算一遍。
    #[test]
    fn total_token_usage_backfills_a_missing_last_usage() {
        let root = fixture_root();
        let path =
            root.join("rollout-2026-08-31T07-53-17-11111111-2222-3333-4444-555555555555.jsonl");
        let mut file = fs::File::create(&path).unwrap();
        write_header(&mut file, "gpt-5.6-sol");
        // 第一次:last 与 total 都在,累计 input=10 / output=1
        write_token_count_full(&mut file, "2026-08-31T07:53:20.000Z", (10, 1), (10, 1));
        // 第二次:last 整个缺失,只有累计值涨到 30 / 3 → 应当补出 20 / 2
        write_event(
            &mut file,
            serde_json::json!({
                "timestamp": "2026-08-31T07:53:21.000Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": {
                            "input_tokens": 30,
                            "cached_input_tokens": 0,
                            "output_tokens": 3
                        }
                    }
                }
            }),
        );
        file.flush().unwrap();

        let mut cursors = HashMap::new();
        let records = scan(&root, &mut cursors, true);
        assert_eq!(records.len(), 2, "两次调用都该有记录");
        assert_eq!(records[0].input_tokens, 10);
        assert_eq!(records[0].output_tokens, 1);
        assert_eq!(
            records[1].input_tokens, 20,
            "last 缺失时必须用 total 的增量兜底,而不是丢掉这一次"
        );
        assert_eq!(records[1].output_tokens, 2);
        fs::remove_dir_all(root).unwrap();
    }

    /// 同一份 last 配上没变的 total 是重发,不能再记一次。
    #[test]
    fn repeated_token_count_with_unchanged_total_is_not_counted_twice() {
        let root = fixture_root();
        let path =
            root.join("rollout-2026-08-31T07-53-17-11111111-2222-3333-4444-555555555555.jsonl");
        let mut file = fs::File::create(&path).unwrap();
        write_header(&mut file, "gpt-5.6-sol");
        write_token_count_full(&mut file, "2026-08-31T07:53:20.000Z", (10, 1), (10, 1));
        write_token_count_full(&mut file, "2026-08-31T07:53:21.000Z", (10, 1), (10, 1));
        file.flush().unwrap();

        let mut cursors = HashMap::new();
        let records = scan(&root, &mut cursors, true);
        assert_eq!(records.len(), 1, "累计没涨的重复事件不能再记一笔");
        assert_eq!(records[0].input_tokens, 10);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn truncated_rollout_requests_full_rebuild() {
        let root = fixture_root();
        let path =
            root.join("rollout-2026-08-31T07-53-17-11111111-2222-3333-4444-555555555555.jsonl");
        let mut file = fs::File::create(&path).unwrap();
        write_fixture(&mut file, "gpt-5.6-sol", 10);
        write_token_count(&mut file, "2026-08-31T07:53:21.000Z", 20, 2);
        file.flush().unwrap();
        let original = fs::read_to_string(&path).unwrap();
        let first_line = original.lines().next().unwrap().to_string();

        let mut cursors = HashMap::new();
        {
            let mut state = serde_json::Value::Null;
            let mut ctx = ScanCtx {
                full: false,
                force_full: false,
                upto: None,
                cursors: &mut cursors,
                state: &mut state,
            };
            let recs = scan_roots(std::slice::from_ref(&root), "codex", &mut ctx).unwrap();
            assert_eq!(recs.len(), 2);
            assert!(!ctx.force_full);
        }

        // 截断重写(比原文件短):必须请求全量重建,且本次不得输出记录
        fs::write(&path, format!("{first_line}\n")).unwrap();
        let mut state = serde_json::Value::Null;
        let mut ctx = ScanCtx {
            full: false,
            force_full: false,
            upto: None,
            cursors: &mut cursors,
            state: &mut state,
        };
        let recs = scan_roots(std::slice::from_ref(&root), "codex", &mut ctx).unwrap();
        assert!(ctx.force_full, "截断必须请求全量重建");
        assert!(recs.is_empty(), "截断时不得输出增量记录");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn token_count_after_turn_start_is_an_estimated_speed() {
        let root = fixture_root();
        let path =
            root.join("rollout-2026-08-31T07-53-17-11111111-2222-3333-4444-555555555555.jsonl");
        let mut file = fs::File::create(&path).unwrap();
        write_header(&mut file, "gpt-5.6-sol");
        write_token_count(&mut file, "2026-08-31T07:53:21.000Z", 10, 4);
        drop(file);
        let records = scan(&root, &mut HashMap::new(), true);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].output_tokens, 4);
        assert_eq!(records[0].est_output, 4);
        assert_eq!(records[0].est_ms, 2_000);
        assert_eq!(records[0].gen_ms, 0, "整段回合不是真实吐字速度");
        fs::remove_dir_all(root).unwrap();
    }

    const THREAD: &str = "11111111-2222-3333-4444-555555555555";

    /// 两个根目录(sessions / archived_sessions)一起扫;返回 (输入合计, 是否要求重建)
    fn scan_both(root: &PathBuf, cursors: &mut HashMap<String, FileCursor>) -> (u64, bool) {
        let mut state = serde_json::Value::Null;
        let mut ctx = ScanCtx {
            full: false,
            force_full: false,
            upto: None,
            cursors,
            state: &mut state,
        };
        let roots = [root.join("sessions"), root.join("archived_sessions")];
        let records = scan_roots(&roots, "codex", &mut ctx).unwrap();
        (records.iter().map(|r| r.input_tokens).sum(), ctx.force_full)
    }

    /// 归档只是搬家:沿用旧游标,只计搬家后新增的部分,旧路径的游标不残留
    #[test]
    fn archiving_a_rollout_keeps_its_cursor() {
        let root = fixture_root();
        let name = format!("rollout-2026-08-31T07-53-17-{THREAD}.jsonl");
        let (live, archived) = (root.join("sessions"), root.join("archived_sessions"));
        fs::create_dir_all(&live).unwrap();
        fs::create_dir_all(&archived).unwrap();
        let mut file = fs::File::create(live.join(&name)).unwrap();
        write_fixture(&mut file, "gpt-5.6-sol", 500);
        drop(file);
        let mut cursors = HashMap::new();
        assert_eq!(scan_both(&root, &mut cursors), (500, false));

        fs::rename(live.join(&name), archived.join(&name)).unwrap();
        assert_eq!(scan_both(&root, &mut cursors), (0, false));
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(archived.join(&name))
            .unwrap();
        write_token_count(&mut file, "2026-08-31T07:54:00.000Z", 7, 1);
        assert_eq!(scan_both(&root, &mut cursors), (7, false));
        assert_eq!(cursors.len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    /// resume 写出新文件并重放历史:增量要求重建,重建只计新文件那一份;
    /// 之后新文件即使被归档,也不会改选留在 sessions/ 里的旧副本
    #[test]
    fn resumed_thread_rebuilds_instead_of_adding_the_replay() {
        let root = fixture_root();
        let (live, archived) = (root.join("sessions"), root.join("archived_sessions"));
        fs::create_dir_all(&live).unwrap();
        fs::create_dir_all(&archived).unwrap();
        let old = live.join(format!("rollout-2026-08-31T07-53-17-{THREAD}.jsonl"));
        write_fixture(&mut fs::File::create(&old).unwrap(), "gpt-5.6-sol", 500);
        let mut cursors = HashMap::new();
        assert_eq!(scan_both(&root, &mut cursors), (500, false));

        let name = format!("rollout-2026-09-01T09-00-00-{THREAD}.jsonl");
        let mut file = fs::File::create(live.join(&name)).unwrap();
        write_fixture(&mut file, "gpt-5.6-sol", 500);
        write_token_count(&mut file, "2026-09-01T09:00:10.000Z", 100, 1);
        drop(file);
        assert_eq!(scan_both(&root, &mut cursors), (0, true));
        // 编排层收到要求后清空游标重跑
        cursors.clear();
        assert_eq!(scan_both(&root, &mut cursors), (600, false));

        fs::rename(live.join(&name), archived.join(&name)).unwrap();
        assert_eq!(scan_both(&root, &mut cursors), (0, false));
        fs::remove_dir_all(root).unwrap();
    }
}
