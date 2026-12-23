use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::Result;
use crate::model::{iso_to_ms, plausible_gen_ms, UsageRecord};
use crate::paths;
use crate::providers::jsonl_util::{self, u64f};
use crate::providers::{AgentProvider, ScanCtx};

pub struct PiProvider;

const AGENT: &str = "pi";

/// 解析语义版本;变更时启动会全量重建。
/// v1: 去重窗口跨扫描持久化 + 截断转全量重建。
/// v2: message.durationMs 是整段请求耗时,记成估算速度。
pub const PARSER_VERSION: u64 = 2;

impl AgentProvider for PiProvider {
    fn id(&self) -> &str {
        AGENT
    }

    fn display_name(&self) -> &str {
        "Pi"
    }

    fn detect(&self) -> bool {
        paths::pi_sessions().is_dir()
    }

    fn watch_paths(&self) -> Vec<PathBuf> {
        vec![paths::pi_sessions()]
    }

    fn parser_version(&self) -> u64 {
        PARSER_VERSION
    }

    /// usage.cost.total 是美元
    fn native_cost_currency(&self) -> Option<&'static str> {
        Some("USD")
    }

    fn scan(&self, ctx: &mut ScanCtx) -> Result<Vec<UsageRecord>> {
        let root = paths::pi_sessions();
        let mut files = Vec::new();
        jsonl_util::collect_jsonl(&root, 2, &mut files);
        let mut records = Vec::new();
        for file in files {
            if let Err(e) = scan_file(&file, ctx, &mut records) {
                eprintln!("[{}] {}: {}", AGENT, file.display(), e);
            }
        }
        Ok(records)
    }
}

/// 会话文件第一行是 `{type:"session", cwd, ...}`。目录名把分隔符和连字符都写成 `-`,
/// 还原不准,所以优先用这里的原路径。
fn session_cwd(path: &Path) -> Option<String> {
    let mut first = String::new();
    BufReader::new(File::open(path).ok()?)
        .read_line(&mut first)
        .ok()?;
    let head: Value = serde_json::from_str(&first).ok()?;
    let cwd = head.get("cwd")?.as_str()?;
    (!cwd.is_empty()).then(|| cwd.to_string())
}

/// 目录名形如 "--C--Code-app--" 或 "--Users-otae-app--",尽力还原成路径
fn decode_project(dir: &str) -> String {
    let trimmed = dir.trim_matches('-');
    match trimmed.split_once("--") {
        Some((drive, rest)) if drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic() => {
            format!("{drive}:\\{}", rest.replace("--", "\\"))
        }
        _ => format!("/{}", trimmed.replace('-', "/")),
    }
}

/// Pi(badlogic/pi-mono)会话:<编码cwd>/<时间戳>_<uuid>.jsonl,
/// 每行 {type:"message", id, timestamp, message:{model, provider, usage:{input, output,
/// cacheRead, cacheWrite, cost:{total}}}};usage.input 为未缓存输入,自带美元成本
fn scan_file(path: &Path, ctx: &mut ScanCtx, out: &mut Vec<UsageRecord>) -> Result<()> {
    let key = path.to_string_lossy().to_string();
    let mut cursor = ctx.cursors.get(&key).cloned().unwrap_or_default();
    let Some(update) = jsonl_util::read_appended(path, cursor.offset)? else {
        return Ok(());
    };
    if update.truncated {
        // 文件被截断/重写,已入库的贡献无法精确扣减 → 让编排层整 Agent 重建
        ctx.force_full = true;
        return Ok(());
    }
    let file_session = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string());
    let project = session_cwd(path).or_else(|| {
        let dir = path.parent()?.file_name()?.to_str()?;
        Some(decode_project(dir))
    });
    // 去重窗口跨扫描持久化:重复行常分落在两次扫描之间
    let mut order = jsonl_util::load_seen(&cursor);
    let mut seen: HashSet<String> = order.iter().cloned().collect();

    for line in &update.lines {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(usage) = v.pointer("/message/usage") else {
            continue;
        };
        let msg_id = v
            .get("id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let dedup = format!("{}|{}", key, msg_id);
        if !msg_id.is_empty() && seen.contains(&dedup) {
            continue;
        }
        let input = u64f(usage, "input");
        let output = u64f(usage, "output");
        let cache_read = u64f(usage, "cacheRead");
        let cache_write = u64f(usage, "cacheWrite");
        if input + output + cache_read + cache_write == 0 {
            continue;
        }
        let ts = v
            .get("timestamp")
            .and_then(|x| x.as_str())
            .and_then(iso_to_ms)
            .unwrap_or(0);
        // durationMs 是这条回复自己的耗时。0、负数和非整数都不算。
        let est_ms = v
            .pointer("/message/durationMs")
            .or_else(|| v.pointer("/message/duration_ms"))
            .and_then(|n| n.as_i64())
            .filter(|ms| *ms > 0)
            .and_then(plausible_gen_ms)
            .filter(|_| output > 0)
            .unwrap_or(0);
        let r = UsageRecord {
            agent: AGENT.into(),
            session_id: file_session.clone(),
            project: project.clone(),
            model: v
                .pointer("/message/model")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string()),
            provider: v
                .pointer("/message/provider")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string()),
            title: None,
            ts,
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            calls: 1,
            cost: usage
                .pointer("/cost/total")
                .and_then(|x| x.as_f64())
                .unwrap_or(0.0),
            est_output: if est_ms > 0 { output } else { 0 },
            est_ms,
            est_samples: u64::from(est_ms > 0),
            ..Default::default()
        };
        // 只在真正落记录时占用去重 key
        if !msg_id.is_empty() {
            seen.insert(dedup.clone());
            order.push(dedup);
        }
        out.push(r);
    }
    cursor.offset = update.new_offset;
    cursor.size = update.size;
    cursor.mtime_ms = jsonl_util::file_mtime_ms(path);
    jsonl_util::save_seen(&mut cursor, &order);
    ctx.cursors.insert(key, cursor);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{FileCursor, ScanCtx};
    use std::collections::HashMap;
    use std::io::Write;

    fn temp_file(name: &str) -> std::path::PathBuf {
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("otr-pi-{name}-{suffix}.jsonl"))
    }

    fn line(id: &str, input: u64) -> String {
        format!(
            r#"{{"type":"message","id":"{id}","timestamp":"2026-09-01T10:00:00.000Z","message":{{"model":"m","provider":"p","usage":{{"input":{input},"output":1,"cacheRead":0,"cacheWrite":0,"cost":{{"total":0.01}}}}}}}}"#
        )
    }

    #[test]
    fn project_comes_from_the_header_or_else_the_directory_name() {
        let file = temp_file("cwd");
        std::fs::write(&file, "{\"type\":\"session\",\"cwd\":\"/Users/otae/my-app\"}\n").unwrap();
        assert_eq!(session_cwd(&file).as_deref(), Some("/Users/otae/my-app"));
        std::fs::write(&file, format!("{}\n", line("m1", 10))).unwrap();
        assert_eq!(session_cwd(&file), None);
        let _ = std::fs::remove_file(file);

        assert_eq!(decode_project("--Users-otae--"), "/Users/otae");
        assert_eq!(decode_project("--C--Code-app--"), r"C:\Code-app");
    }

    #[test]
    fn duplicate_message_across_scans_is_counted_once() {
        let file = temp_file("dup");
        std::fs::write(&file, format!("{}\n", line("m1", 10))).unwrap();

        let mut cursors: HashMap<String, FileCursor> = HashMap::new();
        let mut out = Vec::new();
        {
            let mut state = serde_json::Value::Null;
            let mut c = ScanCtx {
                full: false,
                force_full: false,
                upto: None,
                cursors: &mut cursors,
                state: &mut state,
            };
            scan_file(&file, &mut c, &mut out).unwrap();
        }
        assert_eq!(out.len(), 1);

        let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
        writeln!(f, "{}", line("m1", 10)).unwrap();
        writeln!(f, "{}", line("m2", 20)).unwrap();
        drop(f);

        let mut out2 = Vec::new();
        {
            let mut state = serde_json::Value::Null;
            let mut c = ScanCtx {
                full: false,
                force_full: false,
                upto: None,
                cursors: &mut cursors,
                state: &mut state,
            };
            scan_file(&file, &mut c, &mut out2).unwrap();
        }
        assert_eq!(out2.len(), 1, "重复行必须跨扫描去重,只剩新消息 m2");
        assert_eq!(out2[0].input_tokens, 20);
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn truncated_file_requests_full_rebuild() {
        let file = temp_file("trunc");
        std::fs::write(&file, format!("{}\n{}\n", line("m1", 10), line("m2", 20))).unwrap();

        let mut cursors: HashMap<String, FileCursor> = HashMap::new();
        let mut out = Vec::new();
        {
            let mut state = serde_json::Value::Null;
            let mut c = ScanCtx {
                full: false,
                force_full: false,
                upto: None,
                cursors: &mut cursors,
                state: &mut state,
            };
            scan_file(&file, &mut c, &mut out).unwrap();
            assert!(!c.force_full);
        }

        std::fs::write(&file, format!("{}\n", line("m1", 10))).unwrap();
        let mut out2 = Vec::new();
        let mut state = serde_json::Value::Null;
        let mut c = ScanCtx {
            full: false,
            force_full: false,
            upto: None,
            cursors: &mut cursors,
            state: &mut state,
        };
        scan_file(&file, &mut c, &mut out2).unwrap();
        assert!(c.force_full, "截断必须请求全量重建");
        assert!(out2.is_empty(), "截断时不得输出增量记录");
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn duration_ms_is_estimated_speed() {
        let file = temp_file("speed");
        let timed = r#"{"type":"message","id":"m1","timestamp":"2026-09-01T10:00:00.000Z","message":{"model":"m","provider":"p","durationMs":2500,"usage":{"input":10,"output":50,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}}}}"#;
        let ignored = r#"{"type":"message","id":"m2","timestamp":"2026-09-01T10:00:01.000Z","message":{"model":"m","provider":"p","durationMs":0,"usage":{"input":10,"output":50,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}}}}"#;
        std::fs::write(&file, format!("{timed}\n{ignored}\n")).unwrap();

        let mut cursors: HashMap<String, FileCursor> = HashMap::new();
        let mut out = Vec::new();
        let mut state = serde_json::Value::Null;
        let mut c = ScanCtx {
            full: false,
            force_full: false,
            upto: None,
            cursors: &mut cursors,
            state: &mut state,
        };
        scan_file(&file, &mut c, &mut out).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].est_output, 50);
        assert_eq!(out[0].est_ms, 2_500);
        assert_eq!(out[0].est_samples, 1);
        assert_eq!(out[0].gen_ms, 0);
        assert_eq!(out[1].est_ms, 0);
        assert_eq!(out[1].est_samples, 0);
        let _ = std::fs::remove_file(file);
    }
}
